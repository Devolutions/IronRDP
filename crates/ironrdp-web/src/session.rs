use core::cell::RefCell;
use core::net::{Ipv4Addr, SocketAddrV4};
use core::num::NonZeroU32;
use core::time::Duration;
use std::rc::Rc;

use crate::canvas::Canvas;
use crate::clipboard;
use crate::clipboard::{ClipboardData, FileMetadata, WasmClipboard, WasmClipboardBackend, WasmClipboardBackendMessage};
use crate::credentials::{Logon, describe_js_value};
use crate::drive::{DriveReply, DriveSpec, WasmDriveBackend, WasmDriveProxy};
use crate::error::IronError;
use crate::held_layout::{HeldLayout, LayoutRequest};
use crate::image::extract_partial_image;
use crate::input::InputTransaction;
use crate::network_client::WasmNetworkClient;
use crate::printer::{JsPrinterStreamCallbacks, WasmPrinter, WasmPrinterBackend, wasm_printer_pair};
use crate::rail::RailCommand;
use crate::rail::desktop::RailDesktop;
use crate::rail::move_size::RoutedInput;
use crate::rdpdr::WasmRdpdrBackend;
use anyhow::Context as _;
use base64::Engine as _;
use futures_channel::mpsc;
use futures_util::io::{ReadHalf, WriteHalf};
use futures_util::{AsyncWriteExt as _, FutureExt as _, StreamExt as _, select};
use gloo_net::websocket;
use gloo_net::websocket::futures::WebSocket;
use gloo_timers::future::IntervalStream;
use iron_remote_desktop::{CursorStyle, DesktopSize, Extension, IronErrorKind};
use ironrdp::cliprdr::CliprdrClient;
use ironrdp::cliprdr::backend::ClipboardMessage;
use ironrdp::cliprdr::pdu::{FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor};
use ironrdp::connector::connection_activation::ConnectionActivationState;
use ironrdp::connector::credssp::{KdcResolution, KerberosConfig};
use ironrdp::connector::{self, ClientConnector};
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::dvc::DrdynvcClient;
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use ironrdp::pdu::rdp::capability_sets::{BitmapCodecs, client_codecs_capabilities};
use ironrdp::pdu::rdp::client_info::{CompressionType, PerformanceFlags, TimezoneInfo};
use ironrdp::rdpdr::pdu::efs::{DEFAULT_PRINTER_DRIVER_NAME, MICROSOFT_PRINT_TO_PDF_DRIVER_NAME};
use ironrdp::rdpdr::{Rdpdr, RdpdrPrinter};
use ironrdp::rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason};
use ironrdp_core::WriteBuf;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_egfx::decode::H264Decoder;
use ironrdp_egfx::pdu::CapabilitySet;
use ironrdp_futures::FramedWrite;
use ironrdp_futures::bytes::BytesMut;
use ironrdp_rail::client::{RailClient, RailControlEvent, RailEvent, RailInputEvent};
use tap::prelude::*;
use tracing::{debug, error, info, trace, warn};
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlCanvasElement;

const DEFAULT_WIDTH: u16 = 1280;
const DEFAULT_HEIGHT: u16 = 720;
const DECODE_POLL_INTERVAL_MS: u32 = 25;

#[derive(Clone, Copy)]
struct SecurityConfig {
    enable_credssp: bool,
    enable_standard_rdp_security: bool,
}

impl SecurityConfig {
    /// Whether the session offers CredSSP, which standard RDP security turns off.
    fn credssp(self) -> bool {
        self.enable_credssp && !self.enable_standard_rdp_security
    }
}

#[derive(Clone, Default)]
pub(crate) struct SessionBuilder(Rc<RefCell<SessionBuilderInner>>);

struct SessionBuilderInner {
    destination: Option<String>,
    proxy_address: Option<String>,
    websocket_protocols: Result<Option<js_sys::Array>, &'static str>,
    auth_token: Option<String>,
    pcb: Option<String>,
    vmconnect: Option<String>,
    entra_assertion_callback: Option<js_sys::Function>,
    /// An error when the extension was given something other than a function, so `connect()` reports the misuse.
    credentials_callback: Result<Option<js_sys::Function>, &'static str>,
    client_name: String,
    desktop_size: DesktopSize,

    render_canvas: Option<HtmlCanvasElement>,
    set_cursor_style_callback: Option<js_sys::Function>,
    set_cursor_style_callback_context: Option<JsValue>,
    remote_clipboard_changed_callback: Option<js_sys::Function>,
    force_clipboard_update_callback: Option<js_sys::Function>,
    canvas_resized_callback: Option<js_sys::Function>,
    // File transfer callbacks
    files_available_callback: Option<js_sys::Function>,
    file_contents_request_callback: Option<js_sys::Function>,
    file_contents_response_callback: Option<js_sys::Function>,
    lock_callback: Option<js_sys::Function>,
    unlock_callback: Option<js_sys::Function>,
    locks_expired_callback: Option<js_sys::Function>,
    format_list_response_callback: Option<js_sys::Function>,

    // Setting printer stream callbacks activates the virtual printer.
    invalid_print_job_stream_callbacks: bool,
    print_job_stream_callbacks: Option<JsPrinterStreamCallbacks>,
    printer_name: Option<String>,
    printer_device_id: Option<u32>,
    printer_driver_name: Option<String>,
    // Set by the `printers` extension; replaces the single printer above.
    // `Err` holds the reason the extension value was rejected.
    printers: Option<Result<Vec<PrinterSpec>, String>>,
    // Set by the `drives` extension; the requests go to `drive_request_callback`.
    drives: Option<Result<Vec<DriveSpec>, String>>,
    drive_request_callback: Option<js_sys::Function>,

    use_display_control: bool,
    // Set by the `remote_app` extension: the program a RemoteApp session starts (`crate::rail`).
    // `Err` holds the reason the extension value was rejected.
    remote_app: Option<Result<ironrdp_rail::pdu::ExecutePdu, String>>,
    rail_windows_callback: Option<js_sys::Function>,
    rail_execute_result_callback: Option<js_sys::Function>,
    audio_playback_adpcm: bool,
    audio_playback_callback: Option<js_sys::Function>,
    audio_input_callback: Option<js_sys::Function>,
    camera_callback: Option<js_sys::Function>,
    camera_name: Option<String>,
    camera_h264: bool,
    enable_credssp: bool,
    enable_standard_rdp_security: bool,
    enable_server_pointer: bool,
    /// The bulk compression requested in the [2.2.1.11.1.1] Info Packet (TS_INFO_PACKET) flags.
    ///
    /// [2.2.1.11.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/732394f5-e2b5-4ac5-8a0a-35345386b0d1
    compression_type: Option<CompressionType>,
    legacy_graphics: bool,
    gfx_h264: bool,
    outbound_message_size_limit: Option<usize>,
    performance_flags: Option<PerformanceFlags>,
    desktop_scale_factor: Option<u32>,
    color_depth: Option<u32>,
    monitor_layout: Option<MonitorLayout>,
    monitor_layout_callback: Option<js_sys::Function>,
    keyboard_layout: u32,
}

impl Default for SessionBuilderInner {
    fn default() -> Self {
        Self {
            destination: None,
            proxy_address: None,
            websocket_protocols: Ok(None),
            auth_token: None,
            pcb: None,
            vmconnect: None,
            remote_app: None,
            rail_windows_callback: None,
            rail_execute_result_callback: None,
            entra_assertion_callback: None,
            credentials_callback: Ok(None),
            client_name: "ironrdp-web".to_owned(),
            desktop_size: DesktopSize {
                width: DEFAULT_WIDTH,
                height: DEFAULT_HEIGHT,
            },

            render_canvas: None,
            set_cursor_style_callback: None,
            set_cursor_style_callback_context: None,
            remote_clipboard_changed_callback: None,
            force_clipboard_update_callback: None,
            canvas_resized_callback: None,
            files_available_callback: None,
            file_contents_request_callback: None,
            file_contents_response_callback: None,
            lock_callback: None,
            unlock_callback: None,
            locks_expired_callback: None,
            format_list_response_callback: None,

            invalid_print_job_stream_callbacks: false,
            print_job_stream_callbacks: None,
            printer_name: None,
            printer_device_id: None,
            printer_driver_name: None,
            printers: None,
            drives: None,
            drive_request_callback: None,

            use_display_control: false,
            audio_playback_adpcm: false,
            audio_playback_callback: None,
            audio_input_callback: None,
            camera_callback: None,
            camera_name: None,
            camera_h264: false,
            enable_credssp: true,
            enable_standard_rdp_security: false,
            enable_server_pointer: true,
            compression_type: None,
            legacy_graphics: false,
            gfx_h264: false,
            outbound_message_size_limit: None,
            performance_flags: None,
            desktop_scale_factor: None,
            color_depth: None,
            monitor_layout: None,
            monitor_layout_callback: None,
            keyboard_layout: 0,
        }
    }
}

impl iron_remote_desktop::SessionBuilder for SessionBuilder {
    type Session = Session;
    type Error = IronError;

    fn create() -> Self {
        Self(Rc::new(RefCell::new(SessionBuilderInner::default())))
    }

    /// Ignored: credentials come from the `credentials_callback` extension.
    fn username(&self, username: String) -> Self {
        // The `iron-remote-desktop` service passes an empty string for a value the application left out.
        if !username.is_empty() {
            warn!("Username is ignored by IronRDP; use the credentials_callback extension");
        }
        self.clone()
    }

    /// Required
    fn destination(&self, destination: String) -> Self {
        self.0.borrow_mut().destination = Some(destination);
        self.clone()
    }

    /// Ignored: the domain comes from the `credentials_callback` extension.
    fn server_domain(&self, server_domain: String) -> Self {
        // The `iron-remote-desktop` service passes an empty string for a value the application left out.
        if !server_domain.is_empty() {
            warn!("Server domain is ignored by IronRDP; use the credentials_callback extension");
        }
        self.clone()
    }

    /// Ignored: credentials come from the `credentials_callback` extension.
    fn password(&self, password: String) -> Self {
        // The `iron-remote-desktop` service passes an empty string for a value the application left out.
        if !password.is_empty() {
            warn!("Password is ignored by IronRDP; use the credentials_callback extension");
        }
        self.clone()
    }

    /// Required
    fn proxy_address(&self, address: String) -> Self {
        self.0.borrow_mut().proxy_address = Some(address);
        self.clone()
    }

    /// Optional
    fn websocket_protocols(&self, protocols: js_sys::Array) -> Self {
        // Copy validated values so later changes to the caller's array cannot change the configuration.
        let protocols = if js_sys::Array::is_array(&protocols) {
            protocols
                .iter()
                .try_fold(js_sys::Array::new(), |copy, protocol| {
                    if !protocol.is_string() {
                        return Err("websocket protocols must be strings");
                    }

                    copy.push(&protocol);
                    Ok(copy)
                })
                .map(|protocols| (protocols.length() != 0).then_some(protocols))
        } else {
            Err("websocket protocols must be an array")
        };

        if let Err(error) = protocols {
            warn!(%error, "Invalid WebSocket protocols");
        }

        self.0.borrow_mut().websocket_protocols = protocols;

        self.clone()
    }

    /// Required
    fn auth_token(&self, token: String) -> Self {
        self.0.borrow_mut().auth_token = Some(token);
        self.clone()
    }

    /// Optional
    fn desktop_size(&self, desktop_size: DesktopSize) -> Self {
        self.0.borrow_mut().desktop_size = desktop_size;
        self.clone()
    }

    /// Optional
    fn render_canvas(&self, canvas: HtmlCanvasElement) -> Self {
        self.0.borrow_mut().render_canvas = Some(canvas);
        self.clone()
    }

    /// Required.
    ///
    /// # Callback signature:
    /// ```typescript
    /// function callback(
    ///     cursor_kind: string,
    ///     cursor_data: string | undefined,
    ///     hotspot_x: number | undefined,
    ///     hotspot_y: number | undefined
    /// ): void
    /// ```
    ///
    /// # Cursor kinds:
    /// - `default` (default system cursor); other arguments are `UNDEFINED`
    /// - `none` (hide cursor); other arguments are `UNDEFINED`
    /// - `url` (custom cursor data URL); `cursor_data` contains the data URL with Base64-encoded
    ///   cursor bitmap; `hotspot_x` and `hotspot_y` are set to the cursor hotspot coordinates.
    fn set_cursor_style_callback(&self, callback: js_sys::Function) -> Self {
        self.0.borrow_mut().set_cursor_style_callback = Some(callback);
        self.clone()
    }

    /// Required.
    fn set_cursor_style_callback_context(&self, context: JsValue) -> Self {
        self.0.borrow_mut().set_cursor_style_callback_context = Some(context);
        self.clone()
    }

    /// Optional
    fn remote_clipboard_changed_callback(&self, callback: js_sys::Function) -> Self {
        self.0.borrow_mut().remote_clipboard_changed_callback = Some(callback);
        self.clone()
    }

    /// Optional
    fn force_clipboard_update_callback(&self, callback: js_sys::Function) -> Self {
        self.0.borrow_mut().force_clipboard_update_callback = Some(callback);
        self.clone()
    }

    /// Sets the function to call, without arguments, after a running session has changed the size of the canvas.
    fn canvas_resized_callback(&self, callback: js_sys::Function) -> Self {
        self.0.borrow_mut().canvas_resized_callback = Some(callback);
        self.clone()
    }

    fn extension(&self, ext: Extension) -> Self {
        iron_remote_desktop::extension_match! {
            match ext;
            |pcb: String| { self.0.borrow_mut().pcb = Some(pcb) };
            |remote_app: JsValue| {
                let parsed = crate::rail::parse_remote_app(&remote_app).map_err(|error| {
                    warn!(%error, "Invalid remote_app");
                    format!("{error:#}")
                });
                self.0.borrow_mut().remote_app = Some(parsed);
            };
            |rail_windows_callback: JsValue| {
                self.0.borrow_mut().rail_windows_callback = rail_windows_callback.dyn_into::<js_sys::Function>().ok();
            };
            |rail_execute_result_callback: JsValue| {
                self.0.borrow_mut().rail_execute_result_callback =
                    rail_execute_result_callback.dyn_into::<js_sys::Function>().ok();
            };
            |vmconnect: String| { self.0.borrow_mut().vmconnect = Some(vmconnect) };
            |entra_assertion: JsValue| {
                // A function signing the RDP assertion (see entra::perform_entra_auth); anything else leaves
                // Microsoft Entra ID sign-in off.
                self.0.borrow_mut().entra_assertion_callback = entra_assertion.dyn_into::<js_sys::Function>().ok();
            };
            |credentials_callback: JsValue| {
                // A function returning the credentials (see Logon::resolve).
                let callback = match credentials_callback.dyn_into::<js_sys::Function>() {
                    Ok(callback) => Ok(Some(callback)),
                    Err(value) => {
                        // The value may hold the credentials themselves, so only its type is logged.
                        error!(value = %describe_js_value(&value), "Invalid credentials_callback extension");
                        Err("credentials_callback extension must be a function")
                    }
                };
                self.0.borrow_mut().credentials_callback = callback;
            };
            |display_control: bool| { self.0.borrow_mut().use_display_control = display_control };
            |audio_playback_adpcm: bool| { self.0.borrow_mut().audio_playback_adpcm = audio_playback_adpcm };
            |audio_playback: JsValue| {
                // A function receiving the audio (see audio::to_js); anything else turns playback off.
                self.0.borrow_mut().audio_playback_callback = audio_playback.dyn_into::<js_sys::Function>().ok();
            };
            |audio_input: JsValue| {
                // A function told when to capture (see audio_input::to_js); anything else turns the microphone off.
                self.0.borrow_mut().audio_input_callback = audio_input.dyn_into::<js_sys::Function>().ok();
            };
            |camera: JsValue| {
                // A function told when to capture (see camera::to_js); anything else turns the camera off.
                self.0.borrow_mut().camera_callback = camera.dyn_into::<js_sys::Function>().ok();
            };
            |camera_name: String| {
                if !camera_name.is_empty() {
                    self.0.borrow_mut().camera_name = Some(camera_name);
                }
            };
            |camera_h264: bool| { self.0.borrow_mut().camera_h264 = camera_h264 };
            |enable_credssp: bool| { self.0.borrow_mut().enable_credssp = enable_credssp };
            |enable_standard_rdp_security: bool| {
                self.0.borrow_mut().enable_standard_rdp_security = enable_standard_rdp_security;
            };
            |enable_server_pointer: bool| { self.0.borrow_mut().enable_server_pointer = enable_server_pointer };
            |enable_compression: bool| {
                // MPPC 64K, the `ironrdp-client` default.
                self.0.borrow_mut().compression_type = enable_compression.then_some(CompressionType::K64);
            };
            |legacy_graphics: bool| { self.0.borrow_mut().legacy_graphics = legacy_graphics };
            |gfx_h264: bool| { self.0.borrow_mut().gfx_h264 = gfx_h264 };
            |outbound_message_size_limit: f64| {
                let limit = if outbound_message_size_limit >= 0.0 && outbound_message_size_limit <= f64::from(u32::MAX) {
                    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    { outbound_message_size_limit as usize }
                } else {
                    warn!(outbound_message_size_limit, "Invalid outbound message size limit; fallback to unlimited");
                    0 // Fallback to no limit for invalid values.
                };
                self.0.borrow_mut().outbound_message_size_limit = if limit > 0 { Some(limit) } else { None };
            };
            |performance_flags: f64| {
                if performance_flags.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&performance_flags) {
                    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let bits = performance_flags as u32;
                    self.0.borrow_mut().performance_flags = Some(PerformanceFlags::from_bits_truncate(bits));
                } else {
                    warn!(performance_flags, "Invalid performance flags; ignored");
                }
            };
            |desktop_scale_factor: f64| {
                // MS-RDPBCGR 2.2.1.3.2: the server ignores a desktop scale factor outside 100 to 500.
                if desktop_scale_factor.fract() == 0.0 && (100.0..=500.0).contains(&desktop_scale_factor) {
                    #[expect(
                        clippy::as_conversions,
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "the integral scale factor is validated in 100..=500"
                    )]
                    let factor = desktop_scale_factor as u32;
                    self.0.borrow_mut().desktop_scale_factor = Some(factor);
                } else {
                    warn!(desktop_scale_factor, "Invalid desktop scale factor; ignored");
                }
            };
            |color_depth: f64| {
                if [15.0, 16.0, 24.0, 32.0].contains(&color_depth) {
                    #[expect(
                        clippy::as_conversions,
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "the color depth is validated against the supported values"
                    )]
                    let depth = color_depth as u32;
                    self.0.borrow_mut().color_depth = Some(depth);
                } else {
                    warn!(color_depth, "Unsupported color depth; ignored");
                }
            };
            |monitor_layout: JsValue| {
                if let Some(layout) = parse_monitor_layout(&monitor_layout) {
                    self.0.borrow_mut().monitor_layout = Some(layout);
                } else {
                    warn!("Invalid monitor layout; ignored");
                }
            };
            |monitor_layout_callback: JsValue| {
                self.0.borrow_mut().monitor_layout_callback = monitor_layout_callback.dyn_into::<js_sys::Function>().ok();
            };
            |client_name: String| {
                if !client_name.is_empty() {
                    self.0.borrow_mut().client_name = client_name;
                }
            };
            |keyboard_layout: f64| {
                if keyboard_layout.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&keyboard_layout) {
                    #[expect(
                        clippy::as_conversions,
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "the integral layout is validated in the u32 range"
                    )]
                    let layout = keyboard_layout as u32;
                    self.0.borrow_mut().keyboard_layout = layout;
                } else {
                    warn!(keyboard_layout, "Invalid keyboard layout; ignored");
                }
            };
            // File transfer callbacks - protocol-specific, routed through extension()
            // rather than dedicated trait methods to keep iron-remote-desktop protocol-agnostic.
            |files_available_callback: JsValue| {
                self.0.borrow_mut().files_available_callback = files_available_callback.dyn_into::<js_sys::Function>().ok();
            };
            |file_contents_request_callback: JsValue| {
                self.0.borrow_mut().file_contents_request_callback = file_contents_request_callback.dyn_into::<js_sys::Function>().ok();
            };
            |file_contents_response_callback: JsValue| {
                self.0.borrow_mut().file_contents_response_callback = file_contents_response_callback.dyn_into::<js_sys::Function>().ok();
            };
            |lock_callback: JsValue| {
                self.0.borrow_mut().lock_callback = lock_callback.dyn_into::<js_sys::Function>().ok();
            };
            |unlock_callback: JsValue| {
                self.0.borrow_mut().unlock_callback = unlock_callback.dyn_into::<js_sys::Function>().ok();
            };
            |locks_expired_callback: JsValue| {
                self.0.borrow_mut().locks_expired_callback = locks_expired_callback.dyn_into::<js_sys::Function>().ok();
            };
            |format_list_response_callback: JsValue| {
                self.0.borrow_mut().format_list_response_callback = format_list_response_callback.dyn_into::<js_sys::Function>().ok();
            };
            |print_job_stream_callbacks: JsValue| {
                let mut inner = self.0.borrow_mut();
                match parse_print_job_stream_callbacks(print_job_stream_callbacks) {
                    Ok(callbacks) => {
                        inner.invalid_print_job_stream_callbacks = false;
                        inner.print_job_stream_callbacks = Some(callbacks);
                    }
                    Err(error) => {
                        inner.invalid_print_job_stream_callbacks = true;
                        inner.print_job_stream_callbacks = None;
                        warn!(%error, "Invalid print_job_stream_callbacks; printer streaming requires onJobData and onJobComplete functions");
                    }
                }
            };
            |printer_name: String| {
                let mut inner = self.0.borrow_mut();
                inner.printer_name = if printer_name.is_empty() { None } else { Some(printer_name) };
            };
            |printer_device_id: f64| {
                let id = if printer_device_id >= 0.0 && printer_device_id <= f64::from(u32::MAX) {
                    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    { printer_device_id as u32 }
                } else {
                    warn!(printer_device_id, "Invalid printer_device_id; falling back to default");
                    0
                };
                let mut inner = self.0.borrow_mut();
                inner.printer_device_id = if id > 0 { Some(id) } else { None };
            };
            |printer_driver_name: String| {
                let mut inner = self.0.borrow_mut();
                inner.printer_driver_name = if printer_driver_name.is_empty() {
                    None
                } else {
                    Some(printer_driver_name)
                };
            };
            |printers: JsValue| {
                let parsed = parse_printers(printers).map_err(|error| {
                    warn!(%error, "Invalid printers");
                    format!("{error:#}")
                });
                self.0.borrow_mut().printers = Some(parsed);
            };
            |drives: JsValue| {
                let parsed = parse_drives(drives).map_err(|error| {
                    warn!(%error, "Invalid drives");
                    format!("{error:#}")
                });
                self.0.borrow_mut().drives = Some(parsed);
            };
            |drive_request_callback: JsValue| {
                self.0.borrow_mut().drive_request_callback = drive_request_callback.dyn_into::<js_sys::Function>().ok();
            };
        }

        self.clone()
    }

    async fn connect(&self) -> Result<Self::Session, Self::Error> {
        let (
            destination,
            proxy_address,
            websocket_protocols,
            auth_token,
            pcb,
            vmconnect,
            entra_assertion_callback,
            credentials_callback,
            client_name,
            desktop_size,
            render_canvas,
            set_cursor_style_callback,
            set_cursor_style_callback_context,
            remote_clipboard_changed_callback,
            force_clipboard_update_callback,
            canvas_resized_callback,
            files_available_callback,
            file_contents_request_callback,
            file_contents_response_callback,
            lock_callback,
            unlock_callback,
            locks_expired_callback,
            format_list_response_callback,
            invalid_print_job_stream_callbacks,
            print_job_stream_callbacks,
            printer_name,
            printer_device_id,
            printer_driver_name,
            printer_specs,
            drive_specs,
            drive_request_callback,
            outbound_message_size_limit,
            legacy_graphics,
            security,
        );

        {
            let inner = self.0.borrow();

            websocket_protocols = inner.websocket_protocols.clone().map_err(anyhow::Error::msg)?;
            entra_assertion_callback = inner.entra_assertion_callback.clone();
            credentials_callback = inner.credentials_callback.clone().map_err(anyhow::Error::msg)?;
            destination = inner.destination.clone().context("destination missing")?;
            proxy_address = inner.proxy_address.clone().context("proxy_address missing")?;
            auth_token = inner.auth_token.clone().context("auth_token missing")?;
            pcb = inner.pcb.clone();
            vmconnect = inner.vmconnect.clone();
            client_name = inner.client_name.clone();
            desktop_size = inner.desktop_size;

            render_canvas = inner.render_canvas.clone().context("render_canvas missing")?;

            set_cursor_style_callback = inner
                .set_cursor_style_callback
                .clone()
                .context("set_cursor_style_callback missing")?;
            set_cursor_style_callback_context = inner
                .set_cursor_style_callback_context
                .clone()
                .context("set_cursor_style_callback_context missing")?;
            remote_clipboard_changed_callback = inner.remote_clipboard_changed_callback.clone();
            force_clipboard_update_callback = inner.force_clipboard_update_callback.clone();
            // UNTESTED: the callback goes from the builder into the session, without which the page keeps
            // displaying a resized canvas at its old size; no test completes a connection.
            // Check that a change of the server's desktop size reaches the page when changing this.
            canvas_resized_callback = inner.canvas_resized_callback.clone();
            files_available_callback = inner.files_available_callback.clone();
            file_contents_request_callback = inner.file_contents_request_callback.clone();
            file_contents_response_callback = inner.file_contents_response_callback.clone();
            lock_callback = inner.lock_callback.clone();
            unlock_callback = inner.unlock_callback.clone();
            locks_expired_callback = inner.locks_expired_callback.clone();
            format_list_response_callback = inner.format_list_response_callback.clone();
            invalid_print_job_stream_callbacks = inner.invalid_print_job_stream_callbacks;
            print_job_stream_callbacks = inner.print_job_stream_callbacks.clone();
            printer_name = inner.printer_name.clone();
            printer_device_id = inner.printer_device_id;
            printer_driver_name = inner.printer_driver_name.clone();
            printer_specs = inner.printers.clone();
            drive_specs = inner.drives.clone();
            drive_request_callback = inner.drive_request_callback.clone();
            outbound_message_size_limit = inner.outbound_message_size_limit;
            legacy_graphics = inner.legacy_graphics;
            security = SecurityConfig {
                enable_credssp: inner.enable_credssp,
                enable_standard_rdp_security: inner.enable_standard_rdp_security,
            };
        }

        if pcb.is_some() && vmconnect.is_some() {
            return Err(anyhow::Error::msg("generic preconnection blob and VMConnect are mutually exclusive").into());
        }

        if security.enable_standard_rdp_security && vmconnect.is_some() {
            return Err(anyhow::Error::msg("standard RDP security and VMConnect are mutually exclusive").into());
        }

        if entra_assertion_callback.is_some() && (security.enable_standard_rdp_security || vmconnect.is_some()) {
            return Err(
                anyhow::Error::msg("Microsoft Entra ID sign-in excludes standard RDP security and VMConnect").into(),
            );
        }

        if vmconnect.is_some() && !security.credssp() {
            return Err(anyhow::Error::msg("VMConnect requires CredSSP").into());
        }

        // RemoteApp: the program is launched on the RAIL channel once it is up (MS-RDPERP 2.2.2.3.1).
        // An invalid program is refused here, before the user is asked for credentials.
        let (initial_rail_execute, rail_windows_callback, rail_execute_result_callback) = {
            let inner = self.0.borrow();
            let initial_rail_execute = match &inner.remote_app {
                Some(Ok(execute)) => Some(execute.clone()),
                Some(Err(error)) => return Err(anyhow::anyhow!("invalid remote_app extension: {error}").into()),
                None => None,
            };
            (
                initial_rail_execute,
                inner.rail_windows_callback.clone(),
                inner.rail_execute_result_callback.clone(),
            )
        };

        let mut logon = Logon::resolve(
            entra_assertion_callback.is_some(),
            credentials_callback.as_ref(),
            security.credssp(),
        )
        .await?;

        let kdc_proxy_url = logon.kdc_proxy_url.take();

        info!("Connect to RDP host");

        let mut config = build_config(logon, client_name.clone(), desktop_size, legacy_graphics, security);

        // Audio playback (RDPSND) when a callback takes the audio.
        let audio_playback_callback = self.0.borrow().audio_playback_callback.clone();
        let audio_playback_adpcm = self.0.borrow().audio_playback_adpcm;
        config.audio_playback_mode = Some(if audio_playback_callback.is_some() {
            connector::AudioPlaybackMode::Client
        } else {
            connector::AudioPlaybackMode::Disabled
        });

        let enable_server_pointer = self.0.borrow().enable_server_pointer;
        config.enable_server_pointer = enable_server_pointer;
        config.keyboard_layout = self.0.borrow().keyboard_layout;
        config.timezone_info = crate::timezone::browser_timezone_info();

        if let Some(performance_flags) = self.0.borrow().performance_flags {
            config.performance_flags = performance_flags;
        }

        if let (Some(depth), Some(bitmap)) = (self.0.borrow().color_depth, config.bitmap.as_mut()) {
            bitmap.color_depth = depth;
        }

        let monitor_layout = self.0.borrow().monitor_layout.clone();
        let monitor_layout_callback = self.0.borrow().monitor_layout_callback.clone();
        if let Some(layout) = monitor_layout {
            config.desktop_size = layout.desktop_size;
            config.monitor_layout = Some(ironrdp::pdu::gcc::ClientMonitorData {
                monitors: layout.monitors,
            });
        }
        // After the monitor layout, whose desktop the physical size sent with the scale measures.
        if let Some(factor) = self.0.borrow().desktop_scale_factor {
            crate::display_scale::set_desktop_scale_factor(&mut config, factor);
        }

        let rail = initial_rail_execute.is_some().then(|| {
            config.remote_application_mode = true;
            // UNTESTED: the Remote Programs capability set carries this level; no test reaches the Confirm Active
            // PDU. When changing it, check that a Windows server answers the RAIL handshake with a HandshakeEx PDU.
            config.rail_support_level = crate::rail::REMOTE_APP_SUPPORT_LEVEL;
            crate::rail::channel(
                config.client_build,
                config.desktop_size.width,
                config.desktop_size.height,
            )
        });

        // UNTESTED: no test observes the Client Info PDU this ends up in.
        config.compression_type = self.0.borrow().compression_type;

        let (input_events_tx, input_events_rx) = mpsc::unbounded();

        let clipboard = remote_clipboard_changed_callback.clone().map(|callback| {
            WasmClipboard::new(
                clipboard::WasmClipboardMessageProxy::new(input_events_tx.clone()),
                clipboard::JsClipboardCallbacks {
                    on_remote_clipboard_changed: callback,
                    on_force_clipboard_update: force_clipboard_update_callback,
                    on_files_available: files_available_callback,
                    on_file_contents_request: file_contents_request_callback,
                    on_file_contents_response: file_contents_response_callback,
                    on_lock: lock_callback,
                    on_unlock: unlock_callback,
                    on_locks_expired: locks_expired_callback,
                    on_format_list_response: format_list_response_callback,
                },
            )
        });

        if invalid_print_job_stream_callbacks {
            return Err(IronError::from(anyhow::anyhow!(
                "printer redirection requires valid print_job_stream_callbacks"
            )));
        }

        // Build the virtual-printer pair when JS printer callbacks were
        // registered via extension(). Backend is Send (holds the mpsc proxy
        // only) and goes into the SVC processor below; the front-end
        // `WasmPrinter` owns the JS callbacks and lives on `Session`.
        let (printer_backend, printer) = match print_job_stream_callbacks {
            Some(callbacks) => {
                let (backend, printer) = wasm_printer_pair(input_events_tx.clone(), callbacks);
                (Some(backend), Some(printer))
            }
            None => (None, None),
        };

        let drive_specs = match drive_specs {
            Some(Ok(specs)) => specs,
            Some(Err(error)) => {
                return Err(IronError::from(anyhow::anyhow!("invalid drives extension: {error}")));
            }
            None => Vec::new(),
        };
        // UNTESTED: no test runs `connect`. A `drives` list without a callback must fail the connection, since
        // nothing would answer the server's requests for its drives (INTENT.md §drive-callback).
        // When changing this, connect with `drives` and no callback.
        if !drive_specs.is_empty() && drive_request_callback.is_none() {
            return Err(IronError::from(anyhow::anyhow!(
                "drive redirection requires a drive_request_callback"
            )));
        }
        let drive_ids: Vec<u32> = drive_specs.iter().map(|drive| drive.device_id).collect();
        let printers = session_printers(
            printer_specs,
            printer_name,
            printer_device_id,
            printer_driver_name,
            &drive_ids,
        )
        .map_err(IronError::from)?;
        // The callback turns drive redirection on, so drives can be added during the session (`add_drive`) when `drives` announces none at connect.
        let drive_backend = drive_request_callback
            .is_some()
            .then(|| WasmDriveBackend::new(drive_specs, WasmDriveProxy::new(input_events_tx.clone())));

        let ws = if let Some(protocols) = websocket_protocols {
            web_sys::WebSocket::new_with_str_sequence(&proxy_address, &protocols)
                .map_err(|error| anyhow::anyhow!("{error:?}"))
                .and_then(|socket| WebSocket::try_from(socket).map_err(anyhow::Error::from))
        } else {
            WebSocket::open(&proxy_address).map_err(anyhow::Error::from)
        }
        .context("couldn't open WebSocket")?;

        // NOTE: ideally, when the WebSocket can't be opened, the above call should fail with details on why is that
        // (e.g., the proxy hostname could not be resolved, proxy service is not running), but errors are neved
        // bubbled up in practice, so instead we poll the WebSocket state until we know its connected (i.e., the
        // WebSocket handshake is a success and user data can be exchanged).
        loop {
            match ws.state() {
                websocket::State::Closing | websocket::State::Closed => {
                    return Err(IronError::from(anyhow::anyhow!(
                        "failed to connect to {proxy_address} (WebSocket is `{:?}`)",
                        ws.state()
                    ))
                    .with_kind(IronErrorKind::ProxyConnect));
                }
                websocket::State::Connecting => {
                    trace!("WebSocket is connecting to proxy at {proxy_address}...");
                    gloo_timers::future::sleep(Duration::from_millis(50)).await;
                }
                websocket::State::Open => {
                    debug!("WebSocket connected to {proxy_address} with success");
                    break;
                }
            }
        }

        let use_display_control = self.0.borrow().use_display_control;
        let held_layout = HeldLayout::default();

        let audio_input_callback = self.0.borrow().audio_input_callback.clone();
        let audio_input = crate::audio_input::redirect_microphone(&mut config, audio_input_callback.as_ref());

        // Camera redirection (RDPECAM) when a callback takes the capture requests.
        let camera_callback = self.0.borrow().camera_callback.clone();
        let camera = camera_callback.as_ref().map(|_| crate::camera::CameraSink::default());
        let camera_channels = camera
            .as_ref()
            .map(|sink| {
                crate::camera::channels(
                    input_events_tx.clone(),
                    sink.clone(),
                    self.0.borrow().camera_name.clone(),
                    self.0.borrow().camera_h264,
                )
            })
            .transpose()?;

        let gfx_h264 = self.0.borrow().gfx_h264;
        let h264 = if gfx_h264 && !legacy_graphics {
            crate::h264::supported_codec().await
        } else {
            None
        };

        let (connection_result, ws, leftover) = Box::pin(connect(ConnectParams {
            ws,
            config,
            proxy_auth_token: auth_token,
            destination,
            pcb,
            vmconnect,
            kdc_proxy_url,
            entra_assertion_callback,
            clipboard_backend: clipboard.as_ref().map(|clip| clip.backend()),
            printer_backend,
            printers,
            drive_backend,
            computer_name: client_name.clone(),
            use_display_control,
            held_layout: held_layout.clone(),
            audio_backend: audio_playback_callback
                .is_some()
                .then(|| crate::audio::WasmAudioBackend::new(input_events_tx.clone(), audio_playback_adpcm)),
            audio_input_listener: audio_input.as_ref().map(|sink| crate::audio_input::AudioInputListener {
                tx: input_events_tx.clone(),
                sink: sink.clone(),
            }),
            camera_channels,
            legacy_graphics,
            h264: h264.map(|codec| (codec, input_events_tx.clone())),
            rail,
        }))
        .await?;

        info!("Connected!");

        let (rdp_reader, rdp_writer) = futures_util::AsyncReadExt::split(ws);

        let (writer_tx, writer_rx) = mpsc::unbounded();

        let stats = Rc::new(crate::stats::SessionStats::default());

        spawn_local(writer_task(
            Rc::clone(&stats),
            writer_rx,
            rdp_writer,
            outbound_message_size_limit,
        ));

        Ok(Session {
            desktop_size: connection_result.desktop_size,
            input_database: RefCell::new(ironrdp::input::Database::new()),
            writer_tx,
            input_events_tx,

            render_canvas,
            set_cursor_style_callback,
            set_cursor_style_callback_context,
            audio_playback_callback,
            audio_input_callback,
            audio_input,
            camera_callback,
            camera,
            monitor_layout_callback,
            drive_request_callback,
            rail_windows_callback,
            rail_execute_result_callback,
            canvas_resized_callback,
            initial_rail_execute: RefCell::new(initial_rail_execute),
            held_layout,
            stats,

            input_events_rx: RefCell::new(Some(input_events_rx)),
            rdp_reader: RefCell::new(Some((rdp_reader, leftover))),
            connection_result: RefCell::new(Some(connection_result)),
            clipboard: RefCell::new(Some(clipboard)),
            printer: RefCell::new(Some(printer)),
        })
    }
}

#[derive(Clone)]
struct MonitorLayout {
    monitors: Vec<ironrdp::pdu::gcc::Monitor>,
    desktop_size: connector::DesktopSize,
}

/// Parses the [Client Monitor Data] fields left, top, right, bottom and flags for each monitor.
///
/// [Client Monitor Data]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a8029f8e-01e1-4f19-af67-bcad5bdef624
fn parse_monitor_layout(value: &JsValue) -> Option<MonitorLayout> {
    if value.is_null() || value.is_undefined() {
        return None;
    }

    const MONITOR_FIELDS: usize = 5;
    const MAX_MONITOR_VALUES: usize = MONITOR_FIELDS * ironrdp::pdu::gcc::MONITOR_COUNT_MAX;
    let values = js_sys::try_iter(value)
        .ok()??
        .take(MAX_MONITOR_VALUES + 1)
        .map(|v| v.ok()?.as_f64())
        .collect::<Option<Vec<f64>>>()?;
    if values.is_empty() || values.len() % MONITOR_FIELDS != 0 || MAX_MONITOR_VALUES < values.len() {
        return None;
    }
    let int = |v: f64| -> Option<i32> {
        if v.fract() != 0.0 || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&v) {
            return None;
        }
        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            reason = "the integral value is within the i32 range"
        )]
        Some(v as i32)
    };
    let flags = |v: f64| -> Option<u32> {
        if v.fract() != 0.0 || !(0.0..=f64::from(u32::MAX)).contains(&v) {
            return None;
        }
        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the integral value is within the u32 range"
        )]
        Some(v as u32)
    };
    let monitors = values
        .chunks_exact(MONITOR_FIELDS)
        .map(|m| {
            Some(ironrdp::pdu::gcc::Monitor {
                left: int(m[0])?,
                top: int(m[1])?,
                right: int(m[2])?,
                bottom: int(m[3])?,
                flags: ironrdp::pdu::gcc::MonitorFlags::from_bits_retain(flags(m[4])?),
            })
        })
        .collect::<Option<Vec<_>>>()?;

    let (mut left, mut top, mut right, mut bottom) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    let mut has_primary = false;
    for monitor in &monitors {
        if !(monitor.left <= monitor.right && monitor.top <= monitor.bottom) {
            return None;
        }
        if monitor.flags.contains(ironrdp::pdu::gcc::MonitorFlags::PRIMARY) {
            if has_primary || monitor.left != 0 || monitor.top != 0 {
                return None;
            }
            has_primary = true;
        }
        left = left.min(monitor.left);
        top = top.min(monitor.top);
        right = right.max(monitor.right);
        bottom = bottom.max(monitor.bottom);
    }

    let width = i64::from(right).checked_sub(i64::from(left))?.checked_add(1)?;
    let height = i64::from(bottom).checked_sub(i64::from(top))?.checked_add(1)?;
    if !has_primary || !(200..=32_766).contains(&width) || !(200..=32_766).contains(&height) {
        return None;
    }

    Some(MonitorLayout {
        monitors,
        desktop_size: connector::DesktopSize {
            width: u16::try_from(width).ok()?,
            height: u16::try_from(height).ok()?,
        },
    })
}

pub(crate) type FastPathInputEvents = smallvec::SmallVec<[FastPathInputEvent; 2]>;

#[derive(Debug)]
pub(crate) enum RdpInputEvent {
    Cliprdr(ClipboardMessage),
    ClipboardBackend(WasmClipboardBackendMessage),
    /// Printer backend → event loop: a print job finished and its bytes are
    /// ready for delivery to JS. See [`crate::printer::PrinterBackendMessage`].
    Printer(crate::printer::PrinterBackendMessage),
    /// RDPSND backend → event loop: audio for the JS callback. See [`crate::audio::AudioMessage`].
    Audio(crate::audio::AudioMessage),
    /// Microphone backend → event loop: start or stop capturing, for the JS callback.
    AudioInput(crate::audio_input::AudioInputMessage),
    /// Microphone backend → event loop: replies and captured audio for the server, already encoded.
    AudioInputUplink(crate::audio_input::AudioInputUplink),
    /// Camera backend → event loop: a capture request for the JS callback. See [`crate::camera::CameraMessage`].
    Camera(crate::camera::CameraMessage),
    /// Camera backend → event loop: device channel PDUs for the server, already encoded.
    CameraUplink(crate::camera::CameraUplink),
    /// Drive backend → event loop: a filesystem request for the JS callback.
    DriveRequest(crate::drive::DriveRequest),
    /// JS → drive backend: the answer to a [`Self::DriveRequest`].
    DriveReply(DriveReply),
    /// JS → RDPDR channel: a drive to add, or the device ID of one to remove.
    DriveChange(DriveChange),
    FastPath(FastPathInputEvents),
    Resize {
        width: u32,
        height: u32,
        scale_factor: Option<u32>,
        physical_size: Option<(u32, u32)>,
    },
    /// Stop (`false`) or resume (`true`) the server's display updates.
    DisplayUpdates {
        allow: bool,
    },
    TerminateSession,
    /// The graphics pipeline's H.264 decoder finished a picture.
    GraphicsDecoded,
    /// A launch or a window command for the RAIL channel (`crate::rail`).
    Rail(RailCommand),
    /// Time to release what waited for the server's RAIL handshake.
    RailRelease,
}

pub(crate) struct SessionTerminationInfo {
    reason: GracefulDisconnectReason,
}

impl iron_remote_desktop::SessionTerminationInfo for SessionTerminationInfo {
    fn reason(&self) -> String {
        self.reason.to_string()
    }
}

pub(crate) struct Session {
    desktop_size: connector::DesktopSize,
    input_database: RefCell<ironrdp::input::Database>,
    writer_tx: mpsc::UnboundedSender<Vec<u8>>,
    input_events_tx: mpsc::UnboundedSender<RdpInputEvent>,

    render_canvas: HtmlCanvasElement,
    set_cursor_style_callback: js_sys::Function,
    set_cursor_style_callback_context: JsValue,
    audio_playback_callback: Option<js_sys::Function>,
    audio_input_callback: Option<js_sys::Function>,
    /// Takes the PCM that JS captures (`audio_input_data`), when the microphone is on.
    audio_input: Option<crate::audio_input::AudioInputSink>,
    camera_callback: Option<js_sys::Function>,
    /// Takes the frames JS pushes with `camera_sample`, when the camera is on.
    camera: Option<crate::camera::CameraSink>,
    monitor_layout_callback: Option<js_sys::Function>,
    drive_request_callback: Option<js_sys::Function>,
    rail_windows_callback: Option<js_sys::Function>,
    rail_execute_result_callback: Option<js_sys::Function>,
    canvas_resized_callback: Option<js_sys::Function>,
    /// The `remote_app` program, queued on the RAIL channel when `run` starts.
    initial_rail_execute: RefCell<Option<ironrdp_rail::pdu::ExecutePdu>>,
    /// A resize asked for before Display Control was ready, which the channel sends once it is.
    held_layout: HeldLayout,
    stats: Rc<crate::stats::SessionStats>,

    // Consumed when `run` is called
    input_events_rx: RefCell<Option<mpsc::UnboundedReceiver<RdpInputEvent>>>,
    connection_result: RefCell<Option<connector::ConnectionResult>>,
    // Paired with the bytes already read past the end of the connection sequence.
    rdp_reader: RefCell<Option<(ReadHalf<WebSocket>, BytesMut)>>,
    clipboard: RefCell<Option<Option<WasmClipboard>>>,
    printer: RefCell<Option<Option<WasmPrinter>>>,
}

impl Session {
    /// Drives can be added and removed only when a `drive_request_callback` turned drive redirection on at connect.
    /// The capability is negotiated before the session starts.
    // UNTESTED: no test builds a `Session`. Without a callback `addDrive` and `removeDrive` must fail, since
    // nothing would answer the server's requests for a drive (INTENT.md §drive-callback).
    // When changing this, invoke both on a session connected without the callback.
    fn drive_redirection(&self) -> Result<(), IronError> {
        if self.drive_request_callback.is_some() {
            Ok(())
        } else {
            Err(IronError::from(anyhow::Error::msg(
                "drive redirection requires a drive_request_callback",
            )))
        }
    }

    /// Queues a drive change for the session's event loop.
    fn send_drive_change(&self, change: DriveChange) -> Result<JsValue, IronError> {
        self.input_events_tx
            .unbounded_send(RdpInputEvent::DriveChange(change))
            .context("send drive change")
            .map_err(IronError::from)?;
        Ok(JsValue::NULL)
    }

    /// The camera's frame sink, when the `camera` extension turned the camera on.
    fn camera(&self) -> Result<&crate::camera::CameraSink, IronError> {
        self.camera
            .as_ref()
            .ok_or_else(|| IronError::from(anyhow::Error::msg("camera is not enabled")))
    }
    // UNTESTED: The callback receives layouts from a live server.
    // Server interoperability failures can leave the application's monitor geometry stale.
    // When changing these paths, verify activation, reactivation and layout changes with a server.
    fn report_monitor_layout(&self, monitors: &[ironrdp::pdu::gcc::Monitor]) {
        let Some(callback) = &self.monitor_layout_callback else {
            return;
        };
        let values = js_sys::Array::new();
        for monitor in monitors {
            values.push(&JsValue::from(monitor.left));
            values.push(&JsValue::from(monitor.top));
            values.push(&JsValue::from(monitor.right));
            values.push(&JsValue::from(monitor.bottom));
            values.push(&JsValue::from(monitor.flags.bits()));
        }
        if let Err(error) = callback.call1(&JsValue::NULL, &values) {
            warn!(?error, "Monitor layout callback failed");
        }
    }

    /// Resizes the canvas to match `image`, and tells the page when that changed its size.
    fn sync_canvas(
        &self,
        gui: &mut Canvas,
        image: &DecodedImage,
        framebuffer_size: &mut (u16, u16),
    ) -> anyhow::Result<()> {
        if sync_canvas(gui, image, framebuffer_size)?
            && let Some(callback) = &self.canvas_resized_callback
            && let Err(error) = callback.call0(&JsValue::NULL)
        {
            warn!(?error, "Canvas resized callback failed");
        }
        Ok(())
    }

    fn h_send_inputs(&self, inputs: smallvec::SmallVec<[FastPathInputEvent; 2]>) -> Result<(), IronError> {
        if !inputs.is_empty() {
            trace!("Inputs: {inputs:?}");

            self.input_events_tx
                .unbounded_send(RdpInputEvent::FastPath(inputs))
                .context("Send input events to writer task")?;
        }

        Ok(())
    }

    fn set_cursor_style(&self, style: CursorStyle) -> Result<(), IronError> {
        let (kind, data, hotspot_x, hotspot_y) = match style {
            CursorStyle::Default => ("default", None, None, None),
            CursorStyle::Hidden => ("hidden", None, None, None),
            CursorStyle::Url {
                data,
                hotspot_x,
                hotspot_y,
            } => ("url", Some(data), Some(hotspot_x), Some(hotspot_y)),
        };

        let args = js_sys::Array::from_iter([
            JsValue::from_str(kind),
            JsValue::from(data),
            JsValue::from_f64(hotspot_x.unwrap_or_default().into()),
            JsValue::from_f64(hotspot_y.unwrap_or_default().into()),
        ]);

        let _ret = self
            .set_cursor_style_callback
            .apply(&self.set_cursor_style_callback_context, &args)
            .map_err(|e| anyhow::Error::msg(format!("set cursor style callback failed: {e:?}")))?;

        Ok(())
    }

    /// Runs after each step of a RemoteApp session.
    /// It acts on the RAIL channel's events, follows the desktop size, paints what changed and reports the window list.
    /// Returns whether it painted.
    fn present_remote_app(
        &self,
        active_stage: &mut ironrdp::session::ActiveStage,
        rail_desktop: &mut RailDesktop,
        image: &DecodedImage,
        (gui, draw_buffer): (&Canvas, &mut WriteBuf),
    ) -> Result<bool, IronError> {
        let events = active_stage
            .get_svc_processor_mut::<RailClient>()
            .map(RailClient::take_events)
            .unwrap_or_default();
        for event in events {
            match event {
                RailEvent::Handshake { .. } => {
                    let input_events_tx = self.input_events_tx.clone();
                    spawn_local(async move {
                        gloo_timers::future::TimeoutFuture::new(crate::rail::RELEASE_AFTER_HANDSHAKE_MS).await;
                        let _ = input_events_tx.unbounded_send(RdpInputEvent::RailRelease);
                    });
                }
                RailEvent::ExecuteResult(result) => {
                    // UNTESTED: each launch's answer reaches `rail_execute_result_callback`, which is how the page
                    // learns that a program failed to start. When changing this arm, check a launch the server
                    // refuses (a mistyped path answers `fileNotFound`).
                    if result.result != ironrdp_rail::pdu::ExecuteResult::Ok {
                        warn!(program = %result.executable, result = ?result.result, code = result.raw_result, "RemoteApp launch failed");
                    }
                    if let Some(callback) = &self.rail_execute_result_callback
                        && let Err(error) = callback.call1(&JsValue::NULL, &crate::rail::execute_result_to_js(&result))
                    {
                        warn!(?error, "RemoteApp execute result callback failed");
                    }
                }
                RailEvent::Control(RailControlEvent::Cloak(cloak)) => {
                    rail_desktop.cloak(cloak.window_id, cloak.cloaked)
                }
                RailEvent::Control(RailControlEvent::ZOrderSync(sync)) => {
                    rail_desktop.set_marker_window(sync.window_id_marker)
                }
                // UNTESTED: the server's tracking sizes and Move/Size Start and End reach the compositor, which
                // moves or resizes the window on the client; its handling is tested, this wiring is not. When
                // changing these arms, check a drag by a window's title bar and by its corner.
                RailEvent::Control(RailControlEvent::MinMaxInfo(info)) => rail_desktop.set_min_max_info(&info),
                RailEvent::Control(RailControlEvent::LocalMoveSize(move_size)) => {
                    rail_desktop.local_move_size(&move_size)
                }
                other => debug!(?other, "RAIL event"),
            }
        }

        // UNTESTED: after a reactivation at a new size, the compositor follows the desktop image and the server is
        // told the new work area, or maximized windows keep the old size. When changing this, check a resize
        // through Display Control in a RemoteApp session.
        if rail_desktop.size() != (image.width(), image.height()) {
            rail_desktop.resize(image.width(), image.height());
            if let Some(messages) = active_stage
                .get_svc_processor_mut::<RailClient>()
                .map(|rail| rail.update_desktop_size(image.width(), image.height()))
            {
                self.send_rail_messages(active_stage, messages)?;
            }
        }

        // UNTESTED: the commands that grow the windows a reconnect left at 640 x 480 reach the RAIL channel here.
        // The compositor's choice of commands is tested; this forwarding is not.
        // When changing it, reconnect a RemoteApp session smaller than 800 x 600 with a maximized window, and check
        // that the window fills the desktop again.
        for (window_id, command) in rail_desktop.take_window_commands() {
            debug!(
                window_id,
                ?command,
                "Growing a RemoteApp window a reconnect left smaller"
            );
            let event = RailInputEvent::SystemCommand(ironrdp_rail::pdu::SystemCommandPdu { window_id, command });
            let queued = active_stage
                .get_svc_processor_mut::<RailClient>()
                .map(|rail| rail.queue_input(event));
            match queued {
                Some(Ok(messages)) => self.send_rail_messages(active_stage, messages)?,
                Some(Err(error)) => warn!(%error, window_id, "RemoteApp window command refused"),
                None => {}
            }
        }

        let mut painted = false;
        for rect in rail_desktop.compose(image.data(), image.width()) {
            let region = rail_desktop.extract(&rect, draw_buffer);
            gui.draw(draw_buffer.filled_mut(), region)
                .context("draw RemoteApp windows")?;
            draw_buffer.clear();
            painted = true;
        }

        if let Some(windows) = rail_desktop.take_window_list()
            && let Some(callback) = &self.rail_windows_callback
            && let Err(error) = callback.call1(&JsValue::NULL, &crate::rail::window_list_to_js(&windows))
        {
            warn!(?error, "RemoteApp window list callback failed");
        }

        Ok(painted)
    }

    /// Sends what the RAIL channel queued.
    fn send_rail_messages(
        &self,
        active_stage: &ironrdp::session::ActiveStage,
        messages: ironrdp_rail::client::RailSvcMessages,
    ) -> Result<(), IronError> {
        let frame = active_stage.process_svc_processor_messages(messages)?;
        if !frame.is_empty() {
            self.writer_tx
                .unbounded_send(frame)
                .context("Send frame to writer task")?;
        }
        Ok(())
    }
}

/// Processes the browser's input in a RemoteApp session.
/// While a window is moved on the client, the pointer's moves are kept from the server.
/// When the drag ends, the window's new place goes on the RAIL channel ahead of the button's release, which ends the
/// server's move.
fn process_remote_app_input(
    active_stage: &mut ironrdp::session::ActiveStage,
    image: &mut DecodedImage,
    rail_desktop: &mut RailDesktop,
    events: &[FastPathInputEvent],
) -> Result<Vec<ActiveStageOutput>, IronError> {
    let RoutedInput { window_move, events } = rail_desktop.route_input(events);
    let mut outputs = Vec::new();
    if let Some(window_move) = window_move {
        // UNTESTED: the Client Window Move PDU must reach the server before the release that follows it, or the server
        // ends the move where the pointer is and the window jumps.
        // `route_input` is tested; this ordering is not.
        // When changing it, check that a window dragged by its title bar stays where it is let go.
        let messages = active_stage
            .get_svc_processor_mut::<RailClient>()
            .map(|rail| rail.queue_input(RailInputEvent::WindowMove(window_move)));
        match messages {
            Some(Ok(messages)) => outputs.push(ActiveStageOutput::ResponseFrame(
                active_stage.process_svc_processor_messages(messages)?,
            )),
            Some(Err(error)) => warn!(%error, "RemoteApp window move refused"),
            None => {}
        }
    }
    outputs.extend(
        active_stage
            .process_fastpath_input(image, &events)
            .context("fast path input events processing")?,
    );
    Ok(outputs)
}

impl iron_remote_desktop::Session for Session {
    type SessionTerminationInfo = SessionTerminationInfo;
    type InputTransaction = InputTransaction;
    type ClipboardData = ClipboardData;
    type Error = IronError;

    async fn run(&self) -> Result<Self::SessionTerminationInfo, Self::Error> {
        let (rdp_reader, leftover) = self
            .rdp_reader
            .borrow_mut()
            .take()
            .context("RDP session can be started only once")?;

        let mut input_events = self
            .input_events_rx
            .borrow_mut()
            .take()
            .context("RDP session can be started only once")?;

        let connection_result = self
            .connection_result
            .borrow_mut()
            .take()
            .expect("run called only once");

        if let Some(network) = connection_result.network_characteristics {
            self.stats.set_network(network);
        }

        if let Some(layout) = &connection_result.monitor_layout {
            self.report_monitor_layout(&layout.monitors);
        }

        let mut clipboard = self.clipboard.borrow_mut().take().expect("run called only once");
        let mut wasm_printer = self.printer.borrow_mut().take().expect("run called only once");

        let mut framed = ironrdp_futures::LocalFuturesFramed::new_with_leftover(rdp_reader, leftover);

        debug!("Initialize canvas");

        let desktop_width =
            NonZeroU32::new(u32::from(connection_result.desktop_size.width)).context("desktop width is zero")?;
        let desktop_height =
            NonZeroU32::new(u32::from(connection_result.desktop_size.height)).context("desktop height is zero")?;

        ensure_framebuffer_allocatable(connection_result.desktop_size)?;

        let mut gui =
            Canvas::new(self.render_canvas.clone(), desktop_width, desktop_height).context("canvas initialization")?;

        debug!("Canvas initialized");

        info!("Start RDP session");

        let mut image = DecodedImage::new(
            PixelFormat::RgbA32,
            connection_result.desktop_size.width,
            connection_result.desktop_size.height,
        );
        let mut framebuffer_size = (image.width(), image.height());

        // Reused across frames so per-region extraction doesn't allocate on every draw.
        let mut draw_buffer = WriteBuf::new();

        // We retain the factory to drive the Deactivation-Reactivation Sequence locally.
        let activation_factory = connection_result.activation_factory;

        let mut suppress_output_support = connection_result.suppress_output_support;
        let window_support_level = connection_result.window_support_level;

        let mut active_stage = ActiveStageBuilder {
            static_channels: connection_result.static_channels,
            user_channel_id: connection_result.user_channel_id,
            io_channel_id: connection_result.io_channel_id,
            message_channel_id: connection_result.message_channel_id,
            share_id: connection_result.share_id,
            compression_type: connection_result.compression_type,
            enable_server_pointer: connection_result.enable_server_pointer,
            pointer_software_rendering: connection_result.pointer_software_rendering,
        }
        .build();
        // As after a reactivation: without it the session drops the windowing orders of a RemoteApp session.
        active_stage.set_window_support_level(window_support_level);

        // RemoteApp: the windows composed onto the canvas, and the program queued until the RAIL handshake.
        let mut rail_desktop = active_stage
            .get_svc_processor::<RailClient>()
            .is_some()
            .then(|| RailDesktop::new(image.width(), image.height()));
        if let Some(execute) = self.initial_rail_execute.borrow_mut().take() {
            let rail = active_stage
                .get_svc_processor_mut::<RailClient>()
                .context("RemoteApp launch without a RAIL channel")?;
            let messages = rail.queue_execute(execute).context("queue the RemoteApp launch")?;
            self.send_rail_messages(&active_stage, messages)?;
        }

        // Timer interval for driving clipboard lock timeouts (5 second interval)
        let mut cleanup_interval = IntervalStream::new(5_000).fuse();
        // Polls the graphics pipeline while H.264 pictures are pending, so late ones are flushed or given up.
        // UNTESTED: a pending picture is polled at least every 25 ms, so a WebCodecs decoder holding the
        // last picture of an idle stream is flushed; native tests drive `poll_decoded` directly. When
        // changing this loop, check in a browser that a static page paints after its only update.
        // The interval runs only while pictures are pending, so other sessions never wake for it.
        let mut decode_interval = None;

        let disconnect_reason = 'outer: loop {
            let decodes_pending = active_stage
                .get_dvc::<GraphicsPipelineClient>()
                .is_some_and(|gfx| gfx.processor().has_pending_decodes());
            if decodes_pending != decode_interval.is_some() {
                decode_interval = decodes_pending.then(|| IntervalStream::new(DECODE_POLL_INTERVAL_MS).fuse());
            }
            let decode_tick = async {
                match decode_interval.as_mut() {
                    Some(interval) => interval.next().await,
                    None => futures_util::future::pending().await,
                }
            }
            .fuse();
            futures_util::pin_mut!(decode_tick);

            let outputs = select! {
                frame = framed.read_pdu().fuse() => {
                    let (action, payload) = frame.context("read frame")?;
                    trace!(?action, frame_length = payload.len(), "Frame received");
                    self.stats.add_received(payload.len());

                    let mut outputs = active_stage.process(&mut image, action, &payload, framed.last_read_at())?;
                    // UNTESTED: a channel reset frees a withdrawn drive whose removal waited for its cancellations,
                    // and the drive must leave the channel before the next frame, or the restarted channel announces
                    // it again (INTENT.md §removal).
                    // Tests run this step after the reset; when changing this loop, keep it after every frame.
                    outputs.extend(on_rdpdr(&mut active_stage, remove_departed_drives)?);
                    outputs
                }
                input_events = input_events.next() => {
                    let event = input_events.context("read next input events")?;

                    match event {
                        RdpInputEvent::Cliprdr(message) => {
                            if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                                if let Some(svc_messages) = match message {
                                    ClipboardMessage::SendInitiateCopy(formats) => Some(
                                        cliprdr.initiate_copy(&formats)
                                            .context("cliprdr initiate copy")?
                                    ),
                                    ClipboardMessage::SendInitiateFileCopy(files) => Some(
                                        cliprdr.initiate_file_copy(files)
                                            .context("cliprdr initiate file copy")?
                                    ),
                                    ClipboardMessage::SendFormatData(response) => Some(
                                        cliprdr.submit_format_data(response)
                                            .context("cliprdr submit format data")?
                                    ),
                                    ClipboardMessage::SendInitiatePaste(format) => Some(
                                        cliprdr.initiate_paste(format)
                                            .context("cliprdr initiate paste")?
                                    ),
                                    ClipboardMessage::SendFileContentsRequest(request) => Some(
                                        cliprdr.request_file_contents(request)
                                            .context("cliprdr request file contents")?
                                    ),
                                    ClipboardMessage::SendFileContentsResponse(response) => Some(
                                        cliprdr.submit_file_contents(response)
                                            .context("cliprdr submit file contents")?
                                    ),
                                    ClipboardMessage::Error(e) => {
                                        error!(error = %e, "Clipboard backend error");
                                        None
                                    }
                                } {
                                    let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                    // Send the messages to the server
                                    vec![ActiveStageOutput::ResponseFrame(frame)]
                                } else {
                                    // No messages to send to the server
                                    Vec::new()
                                }
                            } else  {
                                warn!("Clipboard event received, but Cliprdr is not available");
                                Vec::new()
                            }
                        }
                        RdpInputEvent::ClipboardBackend(event) => {
                            use crate::clipboard::WasmClipboardBackendMessage;

                            // Handle messages that need direct cliprdr access
                            match event {
                                WasmClipboardBackendMessage::FileContentsRequestSend { stream_id, index, flags, position, size, clip_data_id } => {
                                    if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                                        let request = FileContentsRequest {
                                            stream_id,
                                            index,
                                            flags,
                                            position,
                                            requested_size: size,
                                            data_id: clip_data_id,
                                        };
                                        match cliprdr.request_file_contents(request) {
                                            Ok(svc_messages) => {
                                                let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                                vec![ActiveStageOutput::ResponseFrame(frame)]
                                            }
                                            Err(e) => {
                                                error!(error = %e, "File contents request failed");
                                                Vec::new()
                                            }
                                        }
                                    } else {
                                        warn!("Request file contents received, but Cliprdr is not available");
                                        Vec::new()
                                    }
                                }
                                WasmClipboardBackendMessage::FileContentsResponseSend { stream_id, is_error, data } => {
                                    if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                                        let response = if is_error {
                                            FileContentsResponse::new_error(stream_id)
                                        } else {
                                            FileContentsResponse::new_data_response(stream_id, data)
                                        };
                                        match cliprdr.submit_file_contents(response) {
                                            Ok(svc_messages) => {
                                                let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                                vec![ActiveStageOutput::ResponseFrame(frame)]
                                            }
                                            Err(e) => {
                                                error!(error = %e, "File contents submit failed");
                                                Vec::new()
                                            }
                                        }
                                    } else {
                                        warn!("Submit file contents received, but Cliprdr is not available");
                                        Vec::new()
                                    }
                                }
                                WasmClipboardBackendMessage::InitiateFileCopy { files } => {
                                    if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                                        // Convert FileMetadata to FileDescriptor using the
                                        // validated conversion that checks name length/emptiness
                                        // and sets proper file attributes.
                                        let file_descriptors: Vec<FileDescriptor> = files
                                            .into_iter()
                                            .filter_map(|f| match f.to_file_descriptor() {
                                                Ok(desc) => Some(desc),
                                                Err(e) => {
                                                    warn!(error = format!("{e:#}"), "Skipping file with invalid metadata");
                                                    None
                                                }
                                            })
                                            .collect();

                                        match cliprdr.initiate_file_copy(file_descriptors) {
                                            Ok(svc_messages) => {
                                                let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                                vec![ActiveStageOutput::ResponseFrame(frame)]
                                            }
                                            Err(e) => {
                                                error!(error = %e, "Initiate file copy failed");
                                                Vec::new()
                                            }
                                        }
                                    } else {
                                        warn!("Initiate file copy received, but Cliprdr is not available");
                                        Vec::new()
                                    }
                                }
                                // All other messages are forwarded to clipboard backend
                                other => {
                                    if let Some(clipboard) = &mut clipboard {
                                        clipboard.process_event(other)?;
                                    }
                                    Vec::new()
                                }
                            }
                        }
                        RdpInputEvent::FastPath(events) => match rail_desktop.as_mut() {
                            Some(rail_desktop) => {
                                process_remote_app_input(&mut active_stage, &mut image, rail_desktop, &events)?
                            }
                            None => active_stage
                                .process_fastpath_input(&mut image, &events)
                                .context("fast path input events processing")?,
                        },
                        RdpInputEvent::Resize { width, height, scale_factor, physical_size } => {
                            debug!(width, height, scale_factor, "Resize event received");
                            if width == 0 || height == 0 {
                                warn!("Resize event ignored: width or height is zero");
                                Vec::new()
                            } else if let Some(response_frame) = active_stage.encode_resize(width, height, scale_factor, physical_size) {
                                vec![ActiveStageOutput::ResponseFrame(response_frame?)]
                            } else if active_stage.display_control_ready() == Some(false) {
                                // UNTESTED: no test sends an early resize through this loop; `HeldLayout` is tested.
                                debug!("Resize held until the Display Control capabilities arrive");
                                self.held_layout.hold(LayoutRequest { width, height, scale_factor, physical_size });
                                Vec::new()
                            } else {
                                debug!("Resize event ignored");
                                Vec::new()
                            }
                        },
                        RdpInputEvent::DisplayUpdates { allow } => {
                            // UNTESTED: no test sends a toggle through this loop; `display_updates_toggle` is tested.
                            if let Some(resume) = display_updates_toggle(suppress_output_support, allow, (image.width(), image.height())) {
                                debug!(allow, "Display updates toggled");
                                vec![ActiveStageOutput::ResponseFrame(active_stage.encode_suppress_output(resume)?)]
                            } else {
                                debug!("Display updates toggle ignored: the server does not support Suppress Output");
                                Vec::new()
                            }
                        },
                        RdpInputEvent::Printer(message) => {
                            // The printer backend lives inside the Rdpdr SVC
                            // processor (Send-only); the front-end
                            // `WasmPrinter` owns the JS callback (!Send) and
                            // lives here. Just forward the message.
                            if let Some(ref mut wasm_printer) = wasm_printer {
                                wasm_printer.process_message(message);
                            } else {
                                warn!("Printer event received, but no printer is configured");
                            }
                            Vec::new()
                        }
                        RdpInputEvent::Audio(message) => {
                            if let Some(callback) = &self.audio_playback_callback {
                                if let Err(error) = callback.call1(&JsValue::NULL, &crate::audio::to_js(message)) {
                                    warn!(?error, "Audio playback callback failed");
                                }
                            }
                            Vec::new()
                        }
                        RdpInputEvent::AudioInput(message) => {
                            if let (Some(audio_input), Some(callback)) = (&self.audio_input, &self.audio_input_callback) {
                                audio_input.tell_js(callback, message);
                            }
                            Vec::new()
                        }
                        RdpInputEvent::Camera(message) => {
                            if let Some(callback) = &self.camera_callback {
                                if let Err(error) = callback.call1(&JsValue::NULL, &crate::camera::to_js(message)) {
                                    warn!(?error, "Camera callback failed");
                                }
                            }
                            Vec::new()
                        }
                        RdpInputEvent::AudioInputUplink(uplink) => {
                            // UNTESTED: this queue must not hold messages for long.
                            // What is still queued when the server closes the channel goes out after the Close Response,
                            // and a server that reuses the channel ID would take it for the new channel's.
                            // When changing this loop, stop a recording on a server and check that nothing follows the
                            // Close Response.
                            vec![ActiveStageOutput::ResponseFrame(active_stage.encode_dvc_messages(uplink.into_messages())?)]
                        }
                        RdpInputEvent::CameraUplink(uplink) => {
                            vec![ActiveStageOutput::ResponseFrame(active_stage.encode_dvc_messages(uplink.into_messages())?)]
                        }
                        RdpInputEvent::DriveRequest(request) => {
                            if let Some(callback) = &self.drive_request_callback {
                                if let Err(error) = callback.call1(&JsValue::NULL, &request.to_js()) {
                                    warn!(?error, "Drive request callback failed");
                                }
                            }
                            Vec::new()
                        }
                        RdpInputEvent::DriveReply(reply) => {
                            on_rdpdr(&mut active_stage, |rdpdr| complete_drive_reply(rdpdr, reply))?
                        }
                        RdpInputEvent::DriveChange(change) => {
                            on_rdpdr(&mut active_stage, |rdpdr| change_drive(rdpdr, change))?
                        }
                        RdpInputEvent::TerminateSession => {
                            active_stage.graceful_shutdown()
                                .context("graceful shutdown")?
                        }
                        RdpInputEvent::GraphicsDecoded => {
                            active_stage.poll_graphics_pipeline(&mut image, crate::h264::now())?
                        }
                        RdpInputEvent::Rail(command) => {
                            // UNTESTED: `rail_window_command` and `rail_execute` reach the RAIL channel here; their
                            // parsing is tested, this forwarding is not. When changing it, check that restoring a
                            // minimized window from the page brings it back.
                            let messages = active_stage.get_svc_processor_mut::<RailClient>().map(|rail| match command {
                                RailCommand::Execute(execute) => rail.queue_execute(execute),
                                RailCommand::Window(event) => rail.queue_input(event),
                            });
                            match messages {
                                Some(Ok(messages)) => {
                                    vec![ActiveStageOutput::ResponseFrame(active_stage.process_svc_processor_messages(messages)?)]
                                }
                                Some(Err(error)) => {
                                    warn!(%error, "RemoteApp command refused");
                                    Vec::new()
                                }
                                None => {
                                    warn!("RemoteApp command ignored: the session is not a RemoteApp session");
                                    Vec::new()
                                }
                            }
                        }
                        RdpInputEvent::RailRelease => {
                            match active_stage.get_svc_processor_mut::<RailClient>().map(RailClient::release_queued_after_handshake) {
                                Some(messages) => {
                                    let messages = messages.context("release RemoteApp launches")?;
                                    vec![ActiveStageOutput::ResponseFrame(active_stage.process_svc_processor_messages(messages)?)]
                                }
                                None => Vec::new(),
                            }
                        }
                    }
                }
                _ = decode_tick => {
                    active_stage.poll_graphics_pipeline(&mut image, crate::h264::now())?
                }
                _ = cleanup_interval.next() => {
                    // Drive clipboard lock timeout cleanup
                    if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                        match cliprdr.drive_timeouts() {
                            Ok(svc_messages) => {
                                let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                if !frame.is_empty() {
                                    vec![ActiveStageOutput::ResponseFrame(frame)]
                                } else {
                                    Vec::new()
                                }
                            }
                            Err(e) => {
                                warn!(error = %e, "Clipboard timeout cleanup failed");
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    }
                }
            };

            // UNTESTED: HTML canvas dimensions stay synchronized with `image` after an EGFX
            // `ResetGraphics` PDU updates `DecodedImage` without a `DeactivateAll` sequence,
            // so `gui.draw` never blits post-reset regions onto stale canvas bounds, and the page is
            // told, so it does not display the canvas at its old size; only the size decision
            // (`canvas_resize`) is unit-tested, not the loop placement.
            // Check dynamic resize against an EGFX-capable server when changing this loop.
            self.sync_canvas(&mut gui, &image, &mut framebuffer_size)?;

            let mut drew = false;
            for out in outputs {
                match out {
                    ActiveStageOutput::ResponseFrame(frame) => {
                        self.writer_tx
                            .unbounded_send(frame)
                            .context("Send frame to writer task")?;
                    }
                    ActiveStageOutput::GraphicsUpdate(region) => {
                        if let Some(rail_desktop) = &mut rail_desktop {
                            // RemoteApp shows the desktop image only inside windows drawn from it.
                            // UNTESTED: without Enhanced RemoteApp, the server draws its windows into the desktop
                            // image and they are composed from it. The compositor's handling is tested, this wiring
                            // is not; when changing it, check that typing in a window drawn this way shows.
                            rail_desktop.desktop_image_updated(&region);
                        } else {
                            let region = extract_partial_image(&image, region, &mut draw_buffer);
                            gui.draw(draw_buffer.filled_mut(), region)
                                .context("draw updated region")?;
                            draw_buffer.clear();
                            drew = true;
                        }
                    }
                    ActiveStageOutput::PointerDefault => {
                        self.set_cursor_style(CursorStyle::Default)?;
                    }
                    ActiveStageOutput::PointerHidden => {
                        self.set_cursor_style(CursorStyle::Hidden)?;
                    }
                    ActiveStageOutput::PointerPosition { .. } => {
                        // Not applicable for web.
                    }
                    ActiveStageOutput::PointerBitmap(pointer) => {
                        let fitted = crate::cursor::fit(&pointer)?;
                        let pointer = fitted.as_ref().unwrap_or(&pointer);

                        // Encode PNG.
                        let mut png_buffer = Vec::new();
                        {
                            let mut encoder =
                                png::Encoder::new(&mut png_buffer, u32::from(pointer.width), u32::from(pointer.height));

                            encoder.set_color(png::ColorType::Rgba);
                            encoder.set_depth(png::BitDepth::Eight);
                            encoder.set_compression(png::Compression::Fast);
                            let mut writer = encoder.write_header().context("PNG encoder header write failed")?;
                            writer
                                .write_image_data(&pointer.bitmap_data)
                                .context("failed to encode pointer PNG")?;
                        }

                        // Encode PNG into Base64 data URL.
                        let mut style = "data:image/png;base64,".to_owned();
                        base64::engine::general_purpose::STANDARD.encode_string(png_buffer, &mut style);

                        self.set_cursor_style(CursorStyle::Url {
                            data: style,
                            hotspot_x: pointer.hotspot_x,
                            hotspot_y: pointer.hotspot_y,
                        })?;
                    }
                    ActiveStageOutput::MonitorLayout(monitors) => {
                        debug!(monitor_count = monitors.len(), "Received remote monitor layout");
                        self.report_monitor_layout(&monitors);
                    }
                    ActiveStageOutput::WindowingOrders(orders) => {
                        if let Some(rail_desktop) = &mut rail_desktop {
                            rail_desktop.apply_orders(&orders);
                        }
                    }
                    ActiveStageOutput::WindowSurfaceUpdates(updates) => {
                        // UNTESTED: with Enhanced RemoteApp a window's pixels arrive only as these surface updates.
                        // The compositor's handling is tested, this wiring is not; when changing it, check a
                        // session whose windows come as graphics pipeline surfaces.
                        if let Some(rail_desktop) = &mut rail_desktop {
                            for update in &updates {
                                rail_desktop.apply_surface_pixels(
                                    update.window_id,
                                    (update.width, update.height),
                                    &update.region,
                                    &update.data,
                                );
                            }
                        }
                    }
                    ActiveStageOutput::DeactivateAll => {
                        // Execute the Deactivation-Reactivation Sequence:
                        // https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
                        debug!("Received Server Deactivate All PDU, executing Deactivation-Reactivation Sequence");

                        let mut connection_activation = activation_factory.create();
                        let mut buf = WriteBuf::new();
                        'activation_seq: loop {
                            let written = counted_sequence_step_read(
                                &self.stats,
                                &mut framed,
                                &mut connection_activation,
                                &mut buf,
                            )
                            .await?;

                            if written.size().is_some() {
                                self.writer_tx
                                    .unbounded_send(buf.filled().to_vec())
                                    .context("Send frame to writer task")?;
                            }

                            if let ConnectionActivationState::Finalized {
                                desktop_size,
                                share_id,
                                input_flags: _,
                                enable_server_pointer,
                                pointer_software_rendering,
                                static_channel_chunk_size,
                                window_support_level,
                                suppress_output_support: reactivated_suppress_output_support,
                                ..
                            } = connection_activation.connection_activation_state()
                            {
                                debug!("Deactivation-Reactivation Sequence completed");
                                if let Some(layout) = connection_activation.monitor_layout() {
                                    self.report_monitor_layout(&layout.monitors);
                                }
                                // Release the previous framebuffer first so the probe and the new allocation do not
                                // compete with it for linear memory.
                                drop(image);
                                ensure_framebuffer_allocatable(desktop_size)?;
                                image = DecodedImage::new(PixelFormat::RgbA32, desktop_size.width, desktop_size.height);
                                self.sync_canvas(&mut gui, &image, &mut framebuffer_size)?;
                                if !active_stage.reactivate(
                                    connection_activation.io_channel_id(),
                                    connection_activation.user_channel_id(),
                                    share_id,
                                    enable_server_pointer,
                                    pointer_software_rendering,
                                    static_channel_chunk_size,
                                ) {
                                    return Err(IronError::from(anyhow::anyhow!("invalid static channel chunk size")));
                                }
                                active_stage.set_window_support_level(window_support_level);
                                suppress_output_support = reactivated_suppress_output_support;
                                break 'activation_seq;
                            }
                        }
                    }
                    ActiveStageOutput::MultitransportRequest(pdu) => {
                        debug!(
                            request_id = pdu.request_id,
                            requested_protocol = ?pdu.requested_protocol,
                            "Multitransport request received (UDP transport not implemented)"
                        );
                    }
                    ActiveStageOutput::AutoDetect(request) => {
                        debug!(?request, "Auto-detect");
                        self.stats.take_result(&request);
                    }
                    ActiveStageOutput::AutoReconnectCookie(_) => {
                        debug!("Server Auto-Reconnect Cookie received (automatic reconnection not implemented)");
                    }
                    ActiveStageOutput::LogonErrors(errors) => {
                        debug!(?errors, "Server logon error notification");
                    }
                    ActiveStageOutput::AutoReconnectFailed => {
                        return Err(anyhow::Error::msg("automatic reconnect rejected by server").into());
                    }
                    ActiveStageOutput::ServerRedirection(_) => {
                        return Err(anyhow::Error::msg("server redirection is not supported by the web client").into());
                    }
                    ActiveStageOutput::SaveSessionInfo { logon_complete: true } => {
                        debug!("RDP login complete");
                    }
                    ActiveStageOutput::SaveSessionInfo { logon_complete: false } => {
                        debug!("RDP session info notification");
                    }
                    ActiveStageOutput::SessionId(session_id) => {
                        debug!(session_id, "Remote session ID");
                    }
                    ActiveStageOutput::KeyboardIndicators(indicators) => {
                        debug!(?indicators, "Remote keyboard indicators");
                    }
                    ActiveStageOutput::KeyboardImeStatus(status) => {
                        debug!(?status, "Remote IME status");
                    }
                    ActiveStageOutput::PlaySound(sound) => {
                        debug!(?sound, "Server requested a beep");
                    }
                    ActiveStageOutput::ServerStatus(status) => {
                        debug!(code = status.0, description = status.description(), "Server status");
                    }
                    ActiveStageOutput::Terminate(reason) => break 'outer reason,
                }
            }

            if let Some(rail_desktop) = &mut rail_desktop {
                // UNTESTED: a turn that paints RemoteApp windows counts in `framesDrawn`.
                drew |= self.present_remote_app(&mut active_stage, rail_desktop, &image, (&gui, &mut draw_buffer))?;
            }
            if drew {
                self.stats.add_frame_drawn();
            }
        };

        info!(%disconnect_reason, "RDP session terminated");

        Ok(SessionTerminationInfo {
            reason: disconnect_reason,
        })
    }

    fn desktop_size(&self) -> DesktopSize {
        DesktopSize {
            width: self.desktop_size.width,
            height: self.desktop_size.height,
        }
    }

    fn apply_inputs(&self, transaction: Self::InputTransaction) -> Result<(), Self::Error> {
        let inputs = self.input_database.borrow_mut().apply(transaction);
        self.h_send_inputs(inputs)
    }

    fn release_all_inputs(&self) -> Result<(), Self::Error> {
        let inputs = self.input_database.borrow_mut().release_all();
        self.h_send_inputs(inputs)
    }

    fn synchronize_lock_keys(
        &self,
        scroll_lock: bool,
        num_lock: bool,
        caps_lock: bool,
        kana_lock: bool,
    ) -> Result<(), Self::Error> {
        use ironrdp::pdu::input::fast_path::FastPathInput;

        let event = ironrdp::input::synchronize_event(scroll_lock, num_lock, caps_lock, kana_lock);
        let fastpath_input = FastPathInput::single(event);

        let frame = ironrdp::core::encode_vec(&fastpath_input).context("FastPathInput encoding")?;

        self.writer_tx
            .unbounded_send(frame)
            .context("Send frame to writer task")?;

        Ok(())
    }

    fn shutdown(&self) -> Result<(), Self::Error> {
        self.input_events_tx
            .unbounded_send(RdpInputEvent::TerminateSession)
            .context("failed to send terminate session event to writer task")?;

        Ok(())
    }

    async fn on_clipboard_paste(&self, content: &Self::ClipboardData) -> Result<(), Self::Error> {
        self.input_events_tx
            .unbounded_send(RdpInputEvent::ClipboardBackend(
                WasmClipboardBackendMessage::LocalClipboardChanged(content.clone()),
            ))
            .context("send clipboard backend event")?;

        Ok(())
    }

    fn resize(
        &self,
        width: u32,
        height: u32,
        scale_factor: Option<u32>,
        physical_width: Option<u32>,
        physical_height: Option<u32>,
    ) {
        let given = physical_width.and_then(|width| physical_height.map(|height| (width, height)));
        // UNTESTED: no test calls `resize`; `display_scale::layout_physical_size` is tested.
        let physical_size = crate::display_scale::layout_physical_size(width, height, scale_factor, given);
        if self
            .input_events_tx
            .unbounded_send(RdpInputEvent::Resize {
                width,
                height,
                scale_factor,
                physical_size,
            })
            .is_err()
        {
            warn!("Failed to send resize event, receiver is closed");
        }
    }

    fn supports_unicode_keyboard_shortcuts(&self) -> bool {
        // RDP does not support Unicode keyboard shortcuts.
        // When key combinations are executed, only plain scancode events are allowed to function correctly.
        false
    }

    fn invoke_extension(&self, ext: Extension) -> Result<JsValue, Self::Error> {
        // File transfer operations are protocol-specific (RDPECLIP) and routed
        // through invoke_extension rather than dedicated Session trait methods
        // to keep the iron-remote-desktop trait surface protocol-agnostic.
        iron_remote_desktop::extension_match! {
            match ext;
            |stats: JsValue| {
                let _ = stats;
                return Ok(self.stats.to_js());
            };
            |request_file_contents: JsValue| {
                let obj = into_object(request_file_contents)?;
                let stream_id = get_u32(&obj, "stream_id")?;
                let file_index = get_i32(&obj, "file_index")?;
                let flags = get_u32(&obj, "flags")?;
                let position = get_u64(&obj, "position")?;
                let size = get_u32(&obj, "size")?;
                let clip_data_id = get_u32_opt(&obj, "clip_data_id")?;

                self.input_events_tx
                    .unbounded_send(RdpInputEvent::ClipboardBackend(
                        WasmClipboardBackendMessage::FileContentsRequestSend {
                            stream_id,
                            index: file_index,
                            flags: FileContentsFlags::from_bits_truncate(flags),
                            position,
                            size,
                            clip_data_id,
                        },
                    ))
                    .context("send file contents request")
                    .map_err(IronError::from)?;

                return Ok(JsValue::NULL);
            };
            |submit_file_contents: JsValue| {
                let obj = into_object(submit_file_contents)?;
                let stream_id = get_u32(&obj, "stream_id")?;
                let is_error = get_bool(&obj, "is_error")?;
                let data_val = js_sys::Reflect::get(&obj, &JsValue::from_str("data"))
                    .map_err(|e| IronError::from(anyhow::anyhow!("get property `data`: {e:?}")))?;
                let data = js_sys::Uint8Array::new(&data_val).to_vec();

                self.input_events_tx
                    .unbounded_send(RdpInputEvent::ClipboardBackend(
                        WasmClipboardBackendMessage::FileContentsResponseSend {
                            stream_id,
                            is_error,
                            data,
                        },
                    ))
                    .context("send file contents response")
                    .map_err(IronError::from)?;

                return Ok(JsValue::NULL);
            };
            |rail_window_command: JsValue| {
                let event = crate::rail::parse_window_command(&rail_window_command).map_err(IronError::from)?;
                self.input_events_tx
                    .unbounded_send(RdpInputEvent::Rail(RailCommand::Window(event)))
                    .context("send RemoteApp window command")
                    .map_err(IronError::from)?;
                return Ok(JsValue::NULL);
            };
            |rail_execute: JsValue| {
                let execute = crate::rail::parse_remote_app(&rail_execute).map_err(IronError::from)?;
                self.input_events_tx
                    .unbounded_send(RdpInputEvent::Rail(RailCommand::Execute(execute)))
                    .context("send RemoteApp launch")
                    .map_err(IronError::from)?;
                return Ok(JsValue::NULL);
            };
            |display_updates: JsValue| {
                let allow = display_updates
                    .as_bool()
                    .context("display_updates expects a boolean")
                    .map_err(IronError::from)?;

                self.input_events_tx
                    .unbounded_send(RdpInputEvent::DisplayUpdates { allow })
                    .context("send display updates toggle")
                    .map_err(IronError::from)?;

                return Ok(JsValue::NULL);
            };
            |initiate_file_copy: JsValue| {
                let file_list = parse_file_metadata_array(initiate_file_copy)?;

                self.input_events_tx
                    .unbounded_send(RdpInputEvent::ClipboardBackend(
                        WasmClipboardBackendMessage::InitiateFileCopy { files: file_list },
                    ))
                    .context("send initiate file copy")
                    .map_err(IronError::from)?;

                return Ok(JsValue::NULL);
            };
            |audio_input_data: JsValue| {
                // Interleaved 16-bit little-endian PCM in the format of the last `open` (a Uint8Array).
                let Some(audio_input) = &self.audio_input else {
                    return Err(anyhow::Error::msg("audio input is not enabled").into());
                };
                let data = audio_input_data
                    .dyn_into::<js_sys::Uint8Array>()
                    .map_err(|_| anyhow::Error::msg("audio_input_data expects a Uint8Array"))?;
                return Ok(JsValue::from_bool(audio_input.push(&data.to_vec())));
            };
            |camera_sample: JsValue| {
                let camera = self.camera()?;
                let sample = camera_sample
                    .dyn_into::<js_sys::Uint8Array>()
                    .map_err(|_| IronError::from(anyhow::Error::msg("camera_sample expects a Uint8Array")))?;
                return Ok(JsValue::from_bool(camera.push(sample.to_vec())));
            };
            |camera_wanted: JsValue| {
                drop(camera_wanted);
                return Ok(JsValue::from(self.camera()?.wanted()));
            };
            |drive_reply: JsValue| {
                let reply = DriveReply::from_js(drive_reply).map_err(IronError::from)?;
                self.input_events_tx
                    .unbounded_send(RdpInputEvent::DriveReply(reply))
                    .context("send drive reply")
                    .map_err(IronError::from)?;
                return Ok(JsValue::NULL);
            };
            |add_drive: JsValue| {
                self.drive_redirection()?;
                let spec = parse_drive(add_drive).map_err(IronError::from)?;
                return self.send_drive_change(DriveChange::Add(spec));
            };
            |remove_drive: JsValue| {
                self.drive_redirection()?;
                let device_id = parse_drive_device_id(&into_object(remove_drive)?).map_err(IronError::from)?;
                return self.send_drive_change(DriveChange::Remove(device_id));
            };
        }

        Err(
            IronError::from(anyhow::Error::msg(format!("unknown extension: {}", ext.ident())))
                .with_kind(IronErrorKind::General),
        )
    }
}

fn into_object(val: JsValue) -> Result<js_sys::Object, IronError> {
    val.dyn_into::<js_sys::Object>()
        .map_err(|_| anyhow::anyhow!("expected object").into())
}

fn get_u32(obj: &js_sys::Object, key: &str) -> Result<u32, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    let f = val
        .as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))?;
    Ok(f64_to_u32_saturating_cast(f))
}

fn get_i32(obj: &js_sys::Object, key: &str) -> Result<i32, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    let f = val
        .as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))?;
    Ok(f64_to_i32_saturating_cast(f))
}

fn get_u64(obj: &js_sys::Object, key: &str) -> Result<u64, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    let f = val
        .as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))?;
    // Validate integer precision before casting
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if !f.is_finite() || f < 0.0 || f.fract() != 0.0 || f > MAX_SAFE_INTEGER {
        return Err(anyhow::anyhow!(
            "property `{key}` must be a finite non-negative integer <= Number.MAX_SAFE_INTEGER (got: {f})"
        )
        .into());
    }
    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(f as u64)
}

fn get_bool(obj: &js_sys::Object, key: &str) -> Result<bool, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    val.as_bool()
        .with_context(|| format!("invalid type for property `{key}`"))
        .map_err(Into::into)
}

fn get_u32_opt(obj: &js_sys::Object, key: &str) -> Result<Option<u32>, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    let f = val
        .as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))?;
    Ok(Some(f64_to_u32_saturating_cast(f)))
}

/// One printer of the `printers` extension.
#[derive(Clone, Debug)]
struct PrinterSpec {
    name: String,
    driver_name: Option<String>,
    device_id: Option<u32>,
    is_default: bool,
    network: bool,
}

fn parse_printers(printers: JsValue) -> anyhow::Result<Vec<PrinterSpec>> {
    let printers = printers
        .dyn_into::<js_sys::Array>()
        .map_err(|_| anyhow::anyhow!("expected an array"))?;
    let mut specs = Vec::new();
    for entry in printers.iter() {
        let entry = entry
            .dyn_into::<js_sys::Object>()
            .map_err(|_| anyhow::anyhow!("expected printer objects"))?;
        let get = |key: &str| {
            js_sys::Reflect::get(&entry, &JsValue::from_str(key)).map_err(|e| anyhow::anyhow!("get `{key}`: {e:?}"))
        };
        let name = printer_property("name", get("name")?, JsValue::as_string)?.context("printer `name` is required")?;
        let driver_name =
            printer_property("driverName", get("driverName")?, JsValue::as_string)?.filter(|driver| !driver.is_empty());
        let device_id = printer_property("deviceId", get("deviceId")?, JsValue::as_f64)?
            .map(|id| rdpdr_device_id(id, "printer"))
            .transpose()?;
        let is_default = printer_property("isDefault", get("isDefault")?, JsValue::as_bool)?.unwrap_or(false);
        let network = printer_property("network", get("network")?, JsValue::as_bool)?.unwrap_or(true);
        specs.push(PrinterSpec {
            name,
            driver_name,
            device_id,
            is_default,
            network,
        });
    }
    validate_printers(&specs)?;
    Ok(specs)
}

/// Reads one property of a printer object. A property that is missing,
/// `undefined` or `null` is `None` and takes its default; a value of the wrong
/// type is an error rather than silently replaced by the default.
fn printer_property<T>(key: &str, value: JsValue, convert: fn(&JsValue) -> Option<T>) -> anyhow::Result<Option<T>> {
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    convert(&value)
        .map(Some)
        .with_context(|| format!("printer `{key}` has the wrong type"))
}

/// An RDPDR device ID is a non-zero `u32` (MS-RDPEFS 2.2.1.3); `kind` names the device in the error.
fn rdpdr_device_id(id: f64, kind: &str) -> anyhow::Result<u32> {
    anyhow::ensure!(
        1.0 <= id && id <= f64::from(u32::MAX) && id.fract() == 0.0,
        "invalid {kind} deviceId {id}"
    );
    Ok(f64_to_u32_saturating_cast(id))
}

fn validate_printers(specs: &[PrinterSpec]) -> anyhow::Result<()> {
    anyhow::ensure!(
        !specs.is_empty(),
        "printers must not be empty; leave the extension out to announce the single default printer"
    );
    anyhow::ensure!(
        specs.iter().filter(|spec| spec.is_default).count() <= 1,
        "at most one printer may be the default"
    );
    for (i, spec) in specs.iter().enumerate() {
        anyhow::ensure!(!spec.name.is_empty(), "printer names must not be empty");
        for other in &specs[..i] {
            anyhow::ensure!(other.name != spec.name, "duplicate printer name {:?}", spec.name);
            anyhow::ensure!(
                spec.device_id.is_none() || other.device_id != spec.device_id,
                "duplicate printer deviceId"
            );
        }
    }
    Ok(())
}

/// Most drives announced in one session.
const MAX_DRIVES: usize = 32;

/// Parses the `drives` extension: `[{ deviceId, name }]`.
fn parse_drives(drives: JsValue) -> anyhow::Result<Vec<DriveSpec>> {
    let drives = drives
        .dyn_into::<js_sys::Array>()
        .map_err(|_| anyhow::anyhow!("expected an array"))?;
    let specs = drives.iter().map(parse_drive).collect::<anyhow::Result<Vec<_>>>()?;
    validate_drives(&specs)?;
    Ok(specs)
}

/// Parses one drive, `{ deviceId, name }`: an entry of `drives`, or the drive `add_drive` adds.
fn parse_drive(drive: JsValue) -> anyhow::Result<DriveSpec> {
    let entry = drive
        .dyn_into::<js_sys::Object>()
        .map_err(|_| anyhow::anyhow!("expected drive objects"))?;
    let name = js_sys::Reflect::get(&entry, &JsValue::from_str("name"))
        .map_err(|e| anyhow::anyhow!("get `name`: {e:?}"))?
        .as_string()
        .context("drive `name` must be a string")?;
    let spec = DriveSpec {
        device_id: parse_drive_device_id(&entry)?,
        name,
    };
    validate_drive(&spec)?;
    Ok(spec)
}

/// The `deviceId` of a drive object.
fn parse_drive_device_id(entry: &js_sys::Object) -> anyhow::Result<u32> {
    let device_id = js_sys::Reflect::get(entry, &JsValue::from_str("deviceId"))
        .map_err(|e| anyhow::anyhow!("get `deviceId`: {e:?}"))?;
    let id = device_id.as_f64().context("drive deviceId must be a number")?;
    rdpdr_device_id(id, "drive")
}

fn validate_drive(spec: &DriveSpec) -> anyhow::Result<()> {
    anyhow::ensure!(!spec.name.is_empty(), "drive names must not be empty");
    anyhow::ensure!(spec.name.len() <= 255, "drive names must be at most 255 bytes");
    Ok(())
}

/// Checks a list of drives that [`parse_drive`] parsed and checked one by one.
fn validate_drives(specs: &[DriveSpec]) -> anyhow::Result<()> {
    anyhow::ensure!(specs.len() <= MAX_DRIVES, "at most {MAX_DRIVES} drives");
    for (i, spec) in specs.iter().enumerate() {
        anyhow::ensure!(
            specs[..i].iter().all(|other| other.device_id != spec.device_id),
            "duplicate drive deviceId"
        );
    }
    Ok(())
}

/// A drive JavaScript adds (`add_drive`) or removes (`remove_drive`) during the session.
#[derive(Debug)]
pub(crate) enum DriveChange {
    Add(DriveSpec),
    Remove(u32),
}

/// Applies `change` to the RDPDR channel and returns the PDUs to send.
/// The server's answer to an added drive reaches JavaScript as an `announced` request, as for a
/// drive announced at connect.
/// A drive that could not be announced at all gets one too, rejected with STATUS_UNSUCCESSFUL.
/// A removed drive is no longer served at once, and its removal goes out after its cancellations
/// ([`WasmDriveBackend::withdraw`]).
/// Removing a device ID that is not a drive JavaScript added does nothing.
fn change_drive(rdpdr: &mut Rdpdr, change: DriveChange) -> Vec<ironrdp_svc::SvcMessage> {
    let mut messages = match change {
        DriveChange::Add(spec) => {
            let device_id = spec.device_id;
            add_drive(rdpdr, spec).unwrap_or_else(|error| {
                warn!(device_id, %error, "Drive could not be added");
                if let Some(drive) = drive_backend(rdpdr) {
                    drive.not_added(device_id);
                }
                Vec::new()
            })
        }
        DriveChange::Remove(device_id) => withdraw_drive(rdpdr, device_id).unwrap_or_else(|error| {
            warn!(device_id, %error, "Drive could not be removed");
            Vec::new()
        }),
    };
    messages.extend(remove_departed_drives(rdpdr));
    messages
}

fn withdraw_drive(rdpdr: &mut Rdpdr, device_id: u32) -> anyhow::Result<Vec<ironrdp_svc::SvcMessage>> {
    let drive = drive_backend(rdpdr).context("no drive backend")?;
    anyhow::ensure!(drive.has_drive(device_id), "no drive has deviceId {device_id}");
    Ok(drive.withdraw(device_id)?)
}

/// Completes JavaScript's reply to a drive request and returns the PDUs to send: the completions
/// it lets go out, then the removals they let go out.
fn complete_drive_reply(rdpdr: &mut Rdpdr, reply: DriveReply) -> Vec<ironrdp_svc::SvcMessage> {
    let Some(drive) = drive_backend(rdpdr) else {
        return Vec::new();
    };
    let mut messages = drive.complete(reply).unwrap_or_else(|error| {
        warn!(%error, "Drive reply could not be completed");
        Vec::new()
    });
    messages.extend(remove_departed_drives(rdpdr));
    messages
}

/// Asks the channel to remove each withdrawn drive whose completions have all gone out; see
/// [`WasmDriveBackend::departing`].
/// The channel holds a removal until the server has answered the drive's announcement, so a drive
/// may be asked for again until then.
fn remove_departed_drives(rdpdr: &mut Rdpdr) -> Vec<ironrdp_svc::SvcMessage> {
    let departing = drive_backend(rdpdr).map(|drive| drive.departing()).unwrap_or_default();
    let mut messages = Vec::new();
    for device_id in departing {
        match rdpdr.remove_drive(device_id) {
            Ok(removal) => messages.extend(removal),
            Err(error) => {
                debug!(device_id, %error, "The channel no longer has the withdrawn drive");
                if let Some(drive) = drive_backend(rdpdr) {
                    drive.departed(device_id);
                }
            }
        }
    }
    messages
}

/// Runs `step` on the RDPDR channel and returns the frame carrying the PDUs it gives, if any.
fn on_rdpdr(
    active_stage: &mut ironrdp::session::ActiveStage,
    step: impl FnOnce(&mut Rdpdr) -> Vec<ironrdp_svc::SvcMessage>,
) -> ironrdp::session::SessionResult<Vec<ActiveStageOutput>> {
    let messages = active_stage
        .get_svc_processor_mut::<Rdpdr>()
        .map(step)
        .unwrap_or_default();
    if messages.is_empty() {
        return Ok(Vec::new());
    }
    let frame =
        active_stage.process_svc_processor_messages(ironrdp_svc::SvcProcessorMessages::<Rdpdr>::new(messages))?;
    Ok(vec![ActiveStageOutput::ResponseFrame(frame)])
}

/// Serves `spec` from the drive backend, then announces it on the channel.
/// The backend serves the drive first because the channel asks it to activate the drive before announcing it.
fn add_drive(rdpdr: &mut Rdpdr, spec: DriveSpec) -> anyhow::Result<Vec<ironrdp_svc::SvcMessage>> {
    anyhow::ensure!(rdpdr.drive_hotplug_available(), "drive redirection is off");
    let drive = drive_backend(rdpdr).context("no drive backend")?;
    anyhow::ensure!(drive.drives().len() < MAX_DRIVES, "at most {MAX_DRIVES} drives");
    let (device_id, name) = (spec.device_id, spec.name.clone());
    drive.add(spec)?;
    rdpdr.add_dynamic_drive(device_id, name).map_err(|error| {
        if let Some(drive) = drive_backend(rdpdr) {
            drive.forget(device_id);
        }
        anyhow::Error::from(error)
    })
}

fn drive_backend(rdpdr: &mut Rdpdr) -> Option<&mut WasmDriveBackend> {
    rdpdr
        .downcast_backend_mut::<WasmRdpdrBackend>()
        .and_then(WasmRdpdrBackend::drive_mut)
}

/// The printers to announce: the `printers` extension when it was set,
/// otherwise the single printer configured by `printerName`, `printerDeviceId`
/// and `printerDriverName`. In both cases a printer without its own driver
/// gets `printerDriverName`, or the platform default when that is unset too.
/// `drive_ids` are the device IDs the drives use, which no printer may take.
fn session_printers(
    specs: Option<Result<Vec<PrinterSpec>, String>>,
    name: Option<String>,
    device_id: Option<u32>,
    driver_name: Option<String>,
    drive_ids: &[u32],
) -> anyhow::Result<Vec<RdpdrPrinter>> {
    let driver_name = driver_name.unwrap_or_else(default_printer_driver_name);
    let printers = match specs {
        Some(Ok(specs)) => redirected_printers(specs, &driver_name, drive_ids),
        Some(Err(error)) => anyhow::bail!("invalid printers extension: {error}"),
        None => {
            // Default to 2 to avoid a potential collision if drive redirection is
            // enabled in the same session.
            let device_id = device_id.unwrap_or(2);
            let name = name.unwrap_or_else(|| "IronRDP Virtual Printer".to_owned());
            vec![RdpdrPrinter::new(device_id, name, driver_name).with_default(true)]
        }
    };
    anyhow::ensure!(
        printers.iter().all(|printer| !drive_ids.contains(&printer.device_id())),
        "a printer and a drive have the same deviceId"
    );
    Ok(printers)
}

/// Turns the `printers` extension into announcements. Printers without a
/// `deviceId` get the lowest ID from 2 up that neither another printer nor a
/// drive (`reserved`) uses, and without a `driverName` the `fallback_driver`.
/// When no printer is marked as the default, the first one is.
fn redirected_printers(specs: Vec<PrinterSpec>, fallback_driver: &str, reserved: &[u32]) -> Vec<RdpdrPrinter> {
    let mut used: Vec<u32> = specs.iter().filter_map(|spec| spec.device_id).collect();
    used.extend_from_slice(reserved);
    let mut next = 2;
    let any_default = specs.iter().any(|spec| spec.is_default);
    specs
        .into_iter()
        .enumerate()
        .map(|(index, spec)| {
            let device_id = spec.device_id.unwrap_or_else(|| {
                while used.contains(&next) {
                    next += 1;
                }
                used.push(next);
                next
            });
            let driver_name = spec.driver_name.unwrap_or_else(|| fallback_driver.to_owned());
            RdpdrPrinter::new(device_id, spec.name, driver_name)
                .with_network(spec.network)
                .with_default(spec.is_default || (!any_default && index == 0))
                .with_explicit_driver(true)
        })
        .collect()
}

fn parse_print_job_stream_callbacks(callbacks: JsValue) -> anyhow::Result<JsPrinterStreamCallbacks> {
    let callbacks = callbacks
        .dyn_into::<js_sys::Object>()
        .map_err(|_| anyhow::anyhow!("expected object"))?;

    Ok(JsPrinterStreamCallbacks {
        on_job_start: get_optional_function(&callbacks, "onJobStart")?,
        on_job_data: get_required_function(&callbacks, "onJobData")?,
        on_job_complete: get_required_function(&callbacks, "onJobComplete")?,
        on_job_error: get_optional_function(&callbacks, "onJobError")?,
        on_printer_announced: get_optional_function(&callbacks, "onPrinterAnnounced")?,
    })
}

fn get_required_function(obj: &js_sys::Object, key: &str) -> anyhow::Result<js_sys::Function> {
    get_optional_function(obj, key)?.with_context(|| format!("missing function `{key}`"))
}

fn get_optional_function(obj: &js_sys::Object, key: &str) -> anyhow::Result<Option<js_sys::Function>> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;

    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }

    val.dyn_into::<js_sys::Function>()
        .map(Some)
        .map_err(|_| anyhow::anyhow!("property `{key}` must be a function"))
}

#[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn f64_to_u32_saturating_cast(f: f64) -> u32 {
    f.clamp(0.0, f64::from(u32::MAX)) as u32
}

#[expect(clippy::as_conversions, clippy::cast_possible_truncation)]
fn f64_to_i32_saturating_cast(f: f64) -> i32 {
    f.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Parse a JsValue (expected to be a JS array of file metadata objects)
/// into a `Vec<FileMetadata>`.
fn parse_file_metadata_array(files: JsValue) -> Result<Vec<FileMetadata>, IronError> {
    let js_array = js_sys::Array::from(&files);
    #[expect(
        clippy::as_conversions,
        reason = "JavaScript array length is u32, safe to convert to usize"
    )]
    let mut file_list = Vec::with_capacity(js_array.length() as usize);

    for i in 0..js_array.length() {
        let file_obj = js_array.get(i);
        let name = js_sys::Reflect::get(&file_obj, &JsValue::from_str("name"))
            .ok()
            .and_then(|v| v.as_string())
            .context("file name is required")?;
        let size_f64 = js_sys::Reflect::get(&file_obj, &JsValue::from_str("size"))
            .ok()
            .and_then(|v| v.as_f64())
            .context("file size is required")?;
        // JS numbers are f64; reject fractional or out-of-safe-integer-range values
        // to avoid silent truncation when casting to u64
        const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
        if !size_f64.is_finite() || size_f64 < 0.0 || size_f64.fract() != 0.0 || size_f64 > MAX_SAFE_INTEGER {
            return Err(anyhow::anyhow!(
                "file size must be a finite non-negative integer <= Number.MAX_SAFE_INTEGER (got: {size_f64})"
            )
            .into());
        }
        #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let size = size_f64 as u64;

        let last_modified_f64 = js_sys::Reflect::get(&file_obj, &JsValue::from_str("lastModified"))
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        // Store as JS timestamp (ms since Unix epoch). FileMetadata::to_file_descriptor()
        // handles the conversion to Windows FILETIME for the wire format.
        const MAX_SAFE_TS: f64 = 9_007_199_254_740_991.0;
        #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let last_modified = if last_modified_f64.is_finite()
            && (0.0..=MAX_SAFE_TS).contains(&last_modified_f64)
            && last_modified_f64.fract() == 0.0
        {
            last_modified_f64 as u64
        } else {
            0
        };

        let path = js_sys::Reflect::get(&file_obj, &JsValue::from_str("path"))
            .ok()
            .and_then(|v| v.as_string())
            .filter(|s| !s.is_empty());

        let is_directory = js_sys::Reflect::get(&file_obj, &JsValue::from_str("isDirectory"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        file_list.push(FileMetadata {
            name,
            path,
            size,
            last_modified,
            is_directory,
        });
    }

    Ok(file_list)
}

#[expect(
    deprecated,
    reason = "a `Config` literal must name every field, including the deprecated one"
)]
fn build_config(
    logon: Logon,
    client_name: String,
    desktop_size: DesktopSize,
    legacy_graphics: bool,
    security: SecurityConfig,
) -> connector::Config {
    // Win7-class servers need 32-bpp lossless bitmaps and no advertised codecs.
    // The 16-bpp lossy configuration carries the whole session only when the server does not
    // negotiate the EGFX pipeline, so it stays the WAN-friendly default.
    let bitmap = if legacy_graphics {
        connector::BitmapConfig {
            color_depth: 32,
            lossy_compression: false,
            codecs: BitmapCodecs(Vec::new()),
            drawing_orders: false,
        }
    } else {
        connector::BitmapConfig {
            color_depth: 16,
            lossy_compression: true,
            codecs: client_codecs_capabilities(&[]).expect("can't panic for &[]"),
            drawing_orders: false,
        }
    };

    let Logon {
        credentials,
        domain,
        autologon,
        ..
    } = logon;

    connector::Config {
        credentials,
        domain,
        enable_tls: !security.enable_standard_rdp_security,
        enable_credssp: security.credssp(),
        enable_standard_rdp_security: security.enable_standard_rdp_security,
        keyboard_type: ironrdp::pdu::gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0, // the server SHOULD use the default active input locale identifier
        keyboard_functional_keys_count: 12,
        connection_type: ironrdp::pdu::gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: connector::DesktopSize {
            width: desktop_size.width,
            height: desktop_size.height,
        },
        monitor_layout: None,
        bitmap: Some(bitmap),
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "fine unless we end up with an insanely big version"
        )]
        client_build: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .map_or(0, |version| version.major * 100 + version.minor * 10 + version.patch)
            .pipe(u32::try_from)
            .expect("fine until major ~42949672"),
        client_name,
        // NOTE: hardcode this value like in freerdp
        // https://github.com/FreeRDP/FreeRDP/blob/4e24b966c86fdf494a782f0dfcfc43a057a2ea60/libfreerdp/core/settings.c#LL49C34-L49C70
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        platform: ironrdp::pdu::rdp::capability_sets::MajorPlatformType::UNSPECIFIED,
        minor_platform: ironrdp::pdu::rdp::capability_sets::MinorPlatformType::UNSPECIFIED,
        compression_type: None,
        enable_server_pointer: true,
        autologon,
        enable_audio_playback: false,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        request_data: None,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: !legacy_graphics,
        rdp_version: ironrdp::pdu::gcc::RdpVersion::V5_PLUS,
        performance_flags: PerformanceFlags::default(),
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        hardware_id: None,
        license_cache: None,
        // The session sets the browser's at connect (crate::timezone).
        timezone_info: TimezoneInfo::default(),
        dynamic_time_zone: None,
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: ironrdp::pdu::rdp::capability_sets::RailSupportLevel::SUPPORTED,
    }
}

/// `ironrdp_futures::single_sequence_step_read`, with the frame it reads counted in the session's figures.
async fn counted_sequence_step_read(
    stats: &crate::stats::SessionStats,
    framed: &mut ironrdp_futures::LocalFuturesFramed<ReadHalf<WebSocket>>,
    sequence: &mut dyn connector::Sequence,
    buf: &mut WriteBuf,
) -> anyhow::Result<connector::Written> {
    buf.clear();
    let Some(hint) = sequence.next_pdu_hint() else {
        return Ok(sequence.step_no_input(buf)?);
    };
    let pdu = framed.read_by_hint(hint).await.context("read frame by hint")?;
    stats.add_received(pdu.len());
    Ok(sequence.step(&pdu, framed.last_read_at(), buf)?)
}

async fn writer_task(
    stats: Rc<crate::stats::SessionStats>,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    rdp_writer: WriteHalf<WebSocket>,
    outbound_limit: Option<usize>,
) {
    debug!("writer task started");

    async fn inner(
        stats: Rc<crate::stats::SessionStats>,
        mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
        mut rdp_writer: WriteHalf<WebSocket>,
        outbound_limit: Option<usize>,
    ) -> anyhow::Result<()> {
        while let Some(frame) = rx.next().await {
            match outbound_limit {
                Some(max_size) if frame.len() > max_size => {
                    // Send in chunks.
                    for chunk in frame.chunks(max_size) {
                        rdp_writer.write_all(chunk).await.context("couldn't write chunk")?;
                        rdp_writer.flush().await.context("couldn't flush chunk")?;
                    }
                }
                _ => {
                    // Send complete frame (default case).
                    rdp_writer.write_all(&frame).await.context("couldn't write frame")?;
                    rdp_writer.flush().await.context("couldn't flush frame")?;
                }
            }
            stats.add_sent(frame.len());
        }

        Ok(())
    }

    match inner(stats, rx, rdp_writer, outbound_limit).await {
        Ok(()) => debug!("writer task ended gracefully"),
        Err(e) => error!("writer task ended unexpectedly: {e:#}"),
    }
}

struct ConnectParams {
    ws: WebSocket,
    config: connector::Config,
    proxy_auth_token: String,
    destination: String,
    pcb: Option<String>,
    vmconnect: Option<String>,
    kdc_proxy_url: Option<String>,
    entra_assertion_callback: Option<js_sys::Function>,
    clipboard_backend: Option<WasmClipboardBackend>,
    printer_backend: Option<WasmPrinterBackend>,
    printers: Vec<RdpdrPrinter>,
    drive_backend: Option<WasmDriveBackend>,
    /// Matches the `client_name` in the connector config; used as the
    /// `computer_name` when constructing the `Rdpdr` processor.
    computer_name: String,
    use_display_control: bool,
    /// The layout the Display Control channel sends when the server's capabilities arrive.
    held_layout: HeldLayout,
    audio_backend: Option<crate::audio::WasmAudioBackend>,
    audio_input_listener: Option<crate::audio_input::AudioInputListener>,
    camera_channels: Option<crate::camera::CameraChannels>,
    legacy_graphics: bool,
    /// The WebCodecs codec string to decode H.264 with, and where to announce finished pictures.
    h264: Option<(&'static str, mpsc::UnboundedSender<RdpInputEvent>)>,
    /// The RAIL channel of a RemoteApp session.
    rail: Option<RailClient>,
}

fn default_printer_driver_name() -> String {
    printer_driver_name_for_macos_major_version(browser_macos_major_version()).to_owned()
}

fn printer_driver_name_for_macos_major_version(macos_major_version: Option<u32>) -> &'static str {
    if macos_major_version.is_some_and(|major| 14 <= major) {
        MICROSOFT_PRINT_TO_PDF_DRIVER_NAME
    } else {
        DEFAULT_PRINTER_DRIVER_NAME
    }
}

#[cfg(target_arch = "wasm32")]
fn browser_macos_major_version() -> Option<u32> {
    let user_agent = web_sys::window()?.navigator().user_agent().ok()?;
    macos_major_version_from_user_agent(&user_agent)
}

#[cfg(not(target_arch = "wasm32"))]
fn browser_macos_major_version() -> Option<u32> {
    None
}

#[cfg(any(target_arch = "wasm32", test))]
fn macos_major_version_from_user_agent(user_agent: &str) -> Option<u32> {
    let (_, version) = user_agent.split_once("Mac OS X ")?;
    version
        .split(|ch: char| !ch.is_ascii_digit())
        .next()
        .and_then(|major| major.parse().ok())
}

struct NoopGraphicsPipelineHandler;
impl GraphicsPipelineHandler for NoopGraphicsPipelineHandler {}

/// The graphics pipeline's handler when the browser decodes no H.264: the capability sets the
/// pipeline offers by default, each with AVC turned off, and version 10.7 without scaled maps.
///
/// The defaults enable AVC in every set past version 8, and the pipeline leaves out the sets it
/// cannot honor, so a client without a decoder would offer version 8 ([MS-RDPEGFX] 2.2.3.1) alone.
/// A version 8.1 set without `AVC420_ENABLED` (2.2.3.2) and a version 10 set with `AVC_DISABLED`
/// (2.2.3.3 to 2.2.3.10) need no H.264.
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
struct AvcDisabledGraphicsPipelineHandler;

impl GraphicsPipelineHandler for AvcDisabledGraphicsPipelineHandler {
    fn capabilities(&self) -> Vec<CapabilitySet> {
        NoopGraphicsPipelineHandler
            .capabilities()
            .into_iter()
            .filter_map(without_avc)
            .map(without_scaled_maps)
            .collect()
    }
}

/// The graphics pipeline's handler when the browser decodes H.264: the capability sets the pipeline
/// offers by default, with version 10.7 without scaled maps, as without H.264
/// ([`without_scaled_maps`]).
struct H264GraphicsPipelineHandler;

impl GraphicsPipelineHandler for H264GraphicsPipelineHandler {
    fn capabilities(&self) -> Vec<CapabilitySet> {
        NoopGraphicsPipelineHandler
            .capabilities()
            .into_iter()
            .map(without_scaled_maps)
            .collect()
    }
}

/// `capability`, asking for unscaled surface maps if it is version 10.7 (`SCALEDMAP_DISABLE`,
/// [MS-RDPEGFX] 2.2.3.10).
///
/// Windows Server 2025 maps a RemoteApp window with a Map Surface to Scaled Window PDU (2.2.2.23)
/// whose target is the surface's size, rounded up to a multiple of 64, rather than the window's,
/// and the pipeline, which scales the mapped area to the target, then draws the window stretched
/// and cut off at its edges. Asked for unscaled maps, the server maps windows with Map Surface to
/// Window PDUs (2.2.2.20).
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
fn without_scaled_maps(capability: CapabilitySet) -> CapabilitySet {
    use ironrdp_egfx::pdu::CapabilitiesV107Flags;

    match capability {
        CapabilitySet::V10_7 { flags } => CapabilitySet::V10_7 {
            flags: flags | CapabilitiesV107Flags::SCALEDMAP_DISABLE,
        },
        other => other,
    }
}

/// `capability` with AVC turned off, or none for version 10.1, which has no flags to turn it off
/// with ([MS-RDPEGFX] 2.2.3.4), and for versions 12.1 and 12.2, which carry encoder contexts instead of flags.
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
fn without_avc(capability: CapabilitySet) -> Option<CapabilitySet> {
    use ironrdp_egfx::pdu::{
        CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV103Flags, CapabilitiesV104Flags, CapabilitiesV107Flags,
    };

    let capability = match capability {
        CapabilitySet::V8 { flags } => CapabilitySet::V8 { flags },
        CapabilitySet::V8_1 { flags } => CapabilitySet::V8_1 {
            flags: flags.difference(CapabilitiesV81Flags::AVC420_ENABLED),
        },
        CapabilitySet::V10 { flags } => CapabilitySet::V10 {
            flags: flags | CapabilitiesV10Flags::AVC_DISABLED,
        },
        CapabilitySet::V10_1 | CapabilitySet::V12_1 { .. } | CapabilitySet::V12_2 { .. } => return None,
        CapabilitySet::V10_2 { flags } => CapabilitySet::V10_2 {
            flags: flags | CapabilitiesV10Flags::AVC_DISABLED,
        },
        CapabilitySet::V10_3 { flags } => CapabilitySet::V10_3 {
            flags: flags | CapabilitiesV103Flags::AVC_DISABLED,
        },
        CapabilitySet::V10_4 { flags } => CapabilitySet::V10_4 {
            flags: flags | CapabilitiesV104Flags::AVC_DISABLED,
        },
        CapabilitySet::V10_5 { flags } => CapabilitySet::V10_5 {
            flags: flags | CapabilitiesV104Flags::AVC_DISABLED,
        },
        CapabilitySet::V10_6 { flags } => CapabilitySet::V10_6 {
            flags: flags | CapabilitiesV104Flags::AVC_DISABLED,
        },
        CapabilitySet::V10_6Err { flags } => CapabilitySet::V10_6Err {
            flags: flags | CapabilitiesV104Flags::AVC_DISABLED,
        },
        CapabilitySet::V10_7 { flags } => CapabilitySet::V10_7 {
            flags: flags | CapabilitiesV107Flags::AVC_DISABLED,
        },
    };
    Some(capability)
}

/// The graphics pipeline of a session that decodes no H.264.
fn graphics_pipeline_without_h264() -> GraphicsPipelineClient {
    GraphicsPipelineClient::new(Box::new(AvcDisabledGraphicsPipelineHandler), None)
}

fn attach_audio_and_printer_channels(
    connector: &mut ClientConnector,
    audio_backend: Option<crate::audio::WasmAudioBackend>,
    printer_backend: Option<WasmPrinterBackend>,
    printers: Vec<RdpdrPrinter>,
    drive_backend: Option<WasmDriveBackend>,
    computer_name: String,
) {
    let devices = printer_backend.is_some() || drive_backend.is_some();
    // UNTESTED: Live Windows/GNOME servers must deliver PCM to the registered callback.
    // Channel tests cover local advertisement and negotiation; play a remote sound in the
    // browser when changing this setup to check server interoperability and callback delivery.
    let audio = audio_backend.is_some();
    if let Some(audio_backend) = audio_backend {
        connector.attach_static_channel(Rdpsnd::new(Box::new(audio_backend)));
        // Windows servers require RDPDR to be advertised before sending RDPSND traffic
        // (MS-RDPEA Appendix A<1>); without a printer, advertise it without any devices.
        // https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/deaaab30-d4d6-473e-ac56-3f76c4f6fb24#Appendix_A_1
        if !devices {
            connector.attach_static_channel(Rdpdr::new(
                Box::new(ironrdp::rdpdr::NoopRdpdrBackend),
                computer_name.clone(),
            ));
        }
    }

    if devices {
        // Windows servers only speak on RDPDR when RDPSND is advertised too
        // (MS-RDPEFS Appendix A<1>). Without audio playback, the no-op RDPSND
        // processor satisfies that channel dependency.
        if !audio {
            connector.attach_static_channel(Rdpsnd::new(Box::new(NoopRdpsndBackend)));
        }
        // Drive redirection is configured whenever there is a drive backend, even with no drive yet.
        // The capability must be negotiated for drives added later (`add_drive`).
        let drives: Option<Vec<(u32, String)>> = drive_backend.as_ref().map(|drive| {
            drive
                .drives()
                .iter()
                .map(|spec| (spec.device_id, spec.name.clone()))
                .collect()
        });
        let printers = if printer_backend.is_some() {
            printers
        } else {
            Vec::new()
        };
        let printer_ids = printers.iter().map(RdpdrPrinter::device_id).collect();
        let mut rdpdr = Rdpdr::new(
            Box::new(WasmRdpdrBackend::new(printer_backend, printer_ids, drive_backend)),
            computer_name,
        );
        if let Some(drives) = drives {
            rdpdr = rdpdr.with_drives(Some(drives));
        }
        let rdpdr = printers.into_iter().fold(rdpdr, Rdpdr::with_redirected_printer);
        connector.attach_static_channel(rdpdr);
    }
}

async fn connect(
    ConnectParams {
        ws,
        config,
        proxy_auth_token,
        destination,
        pcb,
        vmconnect,
        kdc_proxy_url,
        entra_assertion_callback,
        clipboard_backend,
        printer_backend,
        printers,
        drive_backend,
        computer_name,
        use_display_control,
        held_layout,
        audio_backend,
        audio_input_listener,
        camera_channels,
        legacy_graphics,
        h264,
        rail,
    }: ConnectParams,
) -> Result<(connector::ConnectionResult, WebSocket, BytesMut), IronError> {
    let mut framed = ironrdp_futures::LocalFuturesFramed::new(ws);

    // In web browser environments, we do not have an easy access to the local address of the socket.
    let dummy_client_addr = core::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 33899));

    let mut connector = ClientConnector::new(config, dummy_client_addr);

    if entra_assertion_callback.is_some() {
        connector = connector.with_entra_auth();
    }

    if let Some(clipboard_backend) = clipboard_backend {
        connector.attach_static_channel(CliprdrClient::new(Box::new(clipboard_backend)));
    }

    if let Some(rail) = rail {
        connector.attach_static_channel(rail);
    }

    attach_audio_and_printer_channels(
        &mut connector,
        audio_backend,
        printer_backend,
        printers,
        drive_backend,
        computer_name,
    );

    let mut dynamic_channels = DrdynvcClient::new();
    if !legacy_graphics {
        // Without an H.264 decoder every version is offered with AVC off. With one, every version
        // is offered: WebCodecs pictures come back as YUV planes, which AVC444 is combined from.
        let gfx = match h264 {
            Some((codec, tx)) => {
                let budget = crate::h264::SessionBudget::new();
                let h264_decoder = move || -> Box<dyn H264Decoder> {
                    let tx = tx.clone();
                    let notify: Rc<dyn Fn()> = Rc::new(move || {
                        let _ = tx.unbounded_send(RdpInputEvent::GraphicsDecoded);
                    });
                    Box::new(crate::h264::WebCodecsDecoder::new(codec, &budget, notify))
                };
                GraphicsPipelineClient::new(Box::new(H264GraphicsPipelineHandler), Some(h264_decoder()))
                    .with_h264_decoder_factory(Box::new(move || Some(h264_decoder())))
            }
            None => graphics_pipeline_without_h264(),
        };
        dynamic_channels = dynamic_channels.with_dynamic_channel(gfx);
    }
    if use_display_control {
        dynamic_channels =
            dynamic_channels.with_dynamic_channel(DisplayControlClient::new(held_layout.on_capabilities()));
    }
    if let Some((enumeration, device)) = camera_channels {
        dynamic_channels = dynamic_channels.with_dynamic_channel(enumeration).with_listener(device);
    }
    // UNTESTED: no test runs `connect`, and without this listener the server's `AUDIO_INPUT` channel is refused.
    // When changing how channels are registered, record in a remote application.
    if let Some(listener) = audio_input_listener {
        dynamic_channels = dynamic_channels.with_listener(listener);
    }
    connector.attach_static_channel(dynamic_channels);

    let kerberos_config = url::Url::parse(kdc_proxy_url.unwrap_or_default().as_str())
        .ok()
        .map(|url| KerberosConfig {
            kdc_resolution: KdcResolution::KdcUrl(Some(url)),
            // HACK: It's supposed to be the computer name of the client, but since it's not easy to retrieve this information in the browser,
            // we set the destination hostname instead because it happens to work.
            hostname: destination.clone(),
        });

    let mut network_client = WasmNetworkClient;
    let server_name = connector::ServerName::from(destination.as_str());
    let (upgraded, server_public_key) = connect_rdcleanpath(
        &mut framed,
        &mut connector,
        &mut network_client,
        RDCleanPathConnectParams {
            server_name: server_name.clone(),
            destination: destination.clone(),
            proxy_auth_token,
            pcb,
            vmconnect,
            kerberos_config: kerberos_config.clone(),
        },
    )
    .await?;

    if let Some(sign_assertion) = &entra_assertion_callback {
        crate::entra::perform_entra_auth(&mut framed, &mut connector, sign_assertion).await?;
    }

    let connection_result = ironrdp_futures::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut network_client,
        server_name,
        server_public_key,
        kerberos_config,
    )
    .await?
    .into_connected()?;

    // The server may send its first session PDUs right behind the last connection PDU.
    // A proxy can deliver them in the same WebSocket message, so they may already be buffered here.
    // Dropping them leaves the server waiting for replies that never come.
    // UNTESTED: No test drives `connect` over a WebSocket, so nothing checks that this leftover reaches `run`.
    // `monitor_layout_tests` covers the other half, where `run` reads a leftover before the socket.
    let (ws, leftover) = framed.into_inner();

    Ok((connection_result, ws, leftover))
}

struct RDCleanPathConnectParams {
    server_name: connector::ServerName,
    destination: String,
    proxy_auth_token: String,
    pcb: Option<String>,
    vmconnect: Option<String>,
    kerberos_config: Option<KerberosConfig>,
}

async fn connect_rdcleanpath<S, N>(
    framed: &mut ironrdp_futures::Framed<S>,
    connector: &mut ClientConnector,
    network_client: &mut N,
    params: RDCleanPathConnectParams,
) -> Result<(ironrdp_futures::Upgraded, Vec<u8>), IronError>
where
    S: ironrdp_futures::FramedRead + FramedWrite,
    N: ironrdp_futures::NetworkClient,
{
    use ironrdp::connector::Sequence as _;
    use x509_cert::der::Decode as _;

    #[derive(Clone, Copy, Debug)]
    struct RDCleanPathHint;

    const RDCLEANPATH_HINT: RDCleanPathHint = RDCleanPathHint;

    impl ironrdp::pdu::PduHint for RDCleanPathHint {
        fn find_size(&self, bytes: &[u8]) -> ironrdp::core::DecodeResult<Option<(bool, usize)>> {
            match ironrdp_rdcleanpath::RDCleanPathPdu::detect(bytes) {
                ironrdp_rdcleanpath::DetectionResult::Detected { total_length, .. } => Ok(Some((true, total_length))),
                ironrdp_rdcleanpath::DetectionResult::NotEnoughBytes => Ok(None),
                ironrdp_rdcleanpath::DetectionResult::Failed => Err(ironrdp::core::other_err!(
                    "RDCleanPathHint",
                    "detection failed (invalid PDU)"
                )),
            }
        }
    }

    let RDCleanPathConnectParams {
        server_name,
        destination,
        proxy_auth_token,
        pcb,
        vmconnect,
        kerberos_config,
    } = params;
    let request_vmconnect = vmconnect.is_some();

    let mut buf = WriteBuf::new();

    info!("Begin connection procedure");

    {
        let rdcleanpath_req = if let Some(pcb_payload) = vmconnect {
            ironrdp_rdcleanpath::RDCleanPathPdu::new_vmconnect_request(destination, proxy_auth_token, pcb_payload)
                .context("build VMConnect RDCleanPath request")?
        } else {
            let connector::ClientConnectorState::ConnectionInitiationSendRequest = connector.state else {
                return Err(anyhow::Error::msg("invalid connector state (send request)").into());
            };

            debug_assert!(connector.next_pdu_hint().is_none());

            let written = connector.step_no_input(&mut buf)?;
            let x224_pdu_len = written.size().expect("written size");
            debug_assert_eq!(x224_pdu_len, buf.filled_len());
            let x224_pdu = buf.filled().to_vec();
            ironrdp_rdcleanpath::RDCleanPathPdu::new_request(x224_pdu, destination, proxy_auth_token, pcb)
                .context("new RDCleanPath request")?
        };
        debug!(message = ?rdcleanpath_req, "Send RDCleanPath request");
        let rdcleanpath_req = rdcleanpath_req.to_der().context("encode RDCleanPath request")?;

        framed
            .write_all(&rdcleanpath_req)
            .await
            .context("couldn't write RDCleanPath request")?;
    }

    {
        let rdcleanpath_res = framed
            .read_by_hint(&RDCLEANPATH_HINT)
            .await
            .context("read RDCleanPath request")?;

        let rdcleanpath_res =
            ironrdp_rdcleanpath::RDCleanPathPdu::from_der(&rdcleanpath_res).context("decode RDCleanPath response")?;

        debug!(message = ?rdcleanpath_res, "Received RDCleanPath PDU");

        let (x224_connection_response, server_cert_chain) = match (
            request_vmconnect,
            rdcleanpath_res.into_message().context("invalid RDCleanPath PDU")?,
        ) {
            (_, ironrdp_rdcleanpath::RDCleanPathMessage::Request { .. })
            | (_, ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectRequest { .. }) => {
                return Err(anyhow::Error::msg("received an unexpected RDCleanPath type (request)").into());
            }
            (
                false,
                ironrdp_rdcleanpath::RDCleanPathMessage::Response {
                    x224_connection_response,
                    server_cert_chain,
                    server_addr: _,
                },
            ) => (Some(x224_connection_response), server_cert_chain),
            (
                true,
                ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectResponse {
                    server_cert_chain,
                    server_addr: _,
                },
            ) => (None, server_cert_chain),
            (true, ironrdp_rdcleanpath::RDCleanPathMessage::Response { .. }) => {
                return Err(
                    anyhow::Error::msg("response from RDCleanPath includes X.224 for a VMConnect request").into(),
                );
            }
            (false, ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectResponse { .. }) => {
                return Err(
                    anyhow::Error::msg("response from RDCleanPath is missing X.224 for an ordinary request").into(),
                );
            }
            (_, ironrdp_rdcleanpath::RDCleanPathMessage::GeneralErr(error)) => {
                let details = iron_remote_desktop::RDCleanPathDetails::new(
                    error.http_status_code,
                    error.wsa_last_error,
                    error.tls_alert_code,
                )
                .with_error_code(error.error_code);
                return Err(
                    IronError::from(anyhow::Error::new(error).context("received an RDCleanPath error"))
                        .with_kind(IronErrorKind::RDCleanPath)
                        .with_rdcleanpath_details(details),
                );
            }
            (
                _,
                ironrdp_rdcleanpath::RDCleanPathMessage::NegotiationErr {
                    x224_connection_response,
                },
            ) => {
                if let Ok(x224_confirm) = ironrdp_core::decode::<
                    ironrdp::pdu::x224::X224<ironrdp::pdu::nego::ConnectionConfirm>,
                >(&x224_connection_response)
                {
                    if let ironrdp::pdu::nego::ConnectionConfirm::Failure { code } = x224_confirm.0 {
                        let negotiation_failure = connector::NegotiationFailure::from(code);
                        return Err(IronError::from(
                            anyhow::Error::new(negotiation_failure).context("RDP negotiation failed"),
                        )
                        .with_kind(IronErrorKind::NegotiationFailure));
                    }
                }

                return Err(
                    IronError::from(anyhow::Error::msg("received an RDCleanPath negotiation error"))
                        .with_kind(IronErrorKind::RDCleanPath),
                );
            }
        };

        let standard_rdp_security = if let Some(x224_connection_response) = x224_connection_response.as_ref() {
            let connector::ClientConnectorState::ConnectionInitiationWaitConfirm { .. } = connector.state else {
                return Err(anyhow::Error::msg("invalid connector state (wait confirm)").into());
            };

            debug_assert!(connector.next_pdu_hint().is_some());

            buf.clear();
            let written = connector.step(x224_connection_response.as_bytes(), None, &mut buf)?;
            debug_assert!(written.is_nothing());

            let connector::ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol } = &connector.state
            else {
                return Err(anyhow::Error::msg("invalid connector state (security upgrade)").into());
            };

            selected_protocol.is_standard_rdp_security()
        } else {
            false
        };

        let server_public_key = if standard_rdp_security {
            // The proxy certificate is used to bind CredSSP to the TLS server. Standard RDP
            // Security with ENCRYPTION_LEVEL_NONE performs neither exchange.
            Vec::new()
        } else {
            let server_cert = server_cert_chain
                .into_iter()
                .next()
                .context("server cert chain missing from rdcleanpath response")?;

            let cert = x509_cert::Certificate::from_der(server_cert.as_bytes())
                .context("failed to decode x509 certificate sent by proxy")?;

            cert.tbs_certificate()
                .subject_public_key_info()
                .subject_public_key
                .as_bytes()
                .context("subject public key BIT STRING is not aligned")?
                .to_owned()
        };

        let upgraded = match x224_connection_response {
            Some(_) => {
                let should_upgrade = ironrdp_futures::skip_connect_begin(connector);
                ironrdp_futures::mark_as_upgraded(should_upgrade, connector)
            }
            None => ironrdp_vmconnect::connect_front(
                ironrdp_vmconnect::pcb_sent_via_proxy(),
                framed,
                connector,
                network_client,
                server_name,
                &server_public_key,
                kerberos_config,
            )
            .await
            .context("connect Hyper-V front over RDCleanPath")?,
        };

        Ok((upgraded, server_public_key))
    }
}

/// Checks that a framebuffer for `desktop_size` can be allocated, so an oversized desktop fails the session instead of
/// aborting in the infallible `DecodedImage::new`.
///
/// The probe frees its reservation before the real allocation. This holds because wasm32 is single-threaded and the
/// canvas backing store lives outside linear memory, so nothing else claims that memory in between.
fn ensure_framebuffer_allocatable(desktop_size: connector::DesktopSize) -> anyhow::Result<()> {
    let connector::DesktopSize { width, height } = desktop_size;

    let len = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|pixels| pixels.checked_mul(usize::from(PixelFormat::RgbA32.bytes_per_pixel())))
        .with_context(|| format!("framebuffer size overflows for a {width}x{height} desktop"))?;

    Vec::<u8>::new()
        .try_reserve_exact(len)
        .with_context(|| format!("not enough memory for a {width}x{height} desktop framebuffer"))?;

    Ok(())
}

/// What a display updates toggle sends.
///
/// Returns `Some(resume)`, with `resume` as taken by `ActiveStage::encode_suppress_output`, when the server supports
/// the Suppress Output PDU, and `None` when it does not and nothing is sent.
fn display_updates_toggle(server_support: bool, allow: bool, desktop_size: (u16, u16)) -> Option<Option<(u16, u16)>> {
    server_support.then_some(allow.then_some(desktop_size))
}

/// Returns the canvas dimensions to apply when the graphics output changed size since it was
/// last tracked, or `None` while the size is unchanged.
fn canvas_resize(
    framebuffer_size: (u16, u16),
    output_size: (u16, u16),
) -> anyhow::Result<Option<(NonZeroU32, NonZeroU32)>> {
    if output_size == framebuffer_size {
        return Ok(None);
    }
    let width = NonZeroU32::new(u32::from(output_size.0)).context("graphics output width is zero")?;
    let height = NonZeroU32::new(u32::from(output_size.1)).context("graphics output height is zero")?;
    Ok(Some((width, height)))
}

/// Resizes the canvas to match the `DecodedImage`, keeping the canvas bounds equal to the image
/// dimensions so `gui.draw` never blits onto a stale backing store.
/// Returns whether the size changed.
fn sync_canvas(gui: &mut Canvas, image: &DecodedImage, framebuffer_size: &mut (u16, u16)) -> anyhow::Result<bool> {
    let output_size = (image.width(), image.height());
    let Some((width, height)) = canvas_resize(*framebuffer_size, output_size)? else {
        return Ok(false);
    };
    gui.resize(width, height);
    *framebuffer_size = output_size;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use futures_util::io::Cursor;
    use iron_remote_desktop::IronError as _;
    use ironrdp_svc::SvcMessage;

    use super::*;

    /// The capability sets a graphics pipeline advertises when its channel opens, decoded as the
    /// server reads them.
    fn advertised_capabilities(mut pipeline: GraphicsPipelineClient) -> Vec<CapabilitySet> {
        use ironrdp::dvc::DvcProcessor as _;
        use ironrdp_egfx::pdu::GfxPdu;

        let messages = pipeline.start(0).expect("open the graphics channel");
        let [message] = messages.as_slice() else {
            panic!(
                "expected one Capabilities Advertise PDU, got {} messages",
                messages.len()
            );
        };
        let bytes = ironrdp_core::encode_vec(message.as_ref()).expect("encode the advertisement");
        let GfxPdu::CapabilitiesAdvertise(advertised) =
            ironrdp_core::decode::<GfxPdu>(&bytes).expect("decode the advertisement")
        else {
            panic!("expected a Capabilities Advertise PDU");
        };
        advertised
            .0
            .iter()
            .map(|capability| {
                capability
                    .parsed()
                    .expect("decode a capability set")
                    .expect("a known capability version")
            })
            .collect()
    }

    // oracle: spec MS-RDPEGFX §2.2.3.2 - a version 8.1 set without AVC420_ENABLED, and §2.2.3.3, §2.2.3.5 to
    // §2.2.3.10 - a version 10 set with AVC_DISABLED, need no H.264 decoder.
    // oracle: reference crates/ironrdp-egfx/src/client/mod.rs - the versions `GraphicsPipelineHandler::capabilities`
    // offers by default, newest first, less 10.1.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn without_h264_every_graphics_version_is_offered_with_avc_off() {
        use ironrdp_egfx::pdu::{
            CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV103Flags, CapabilitiesV104Flags,
            CapabilitiesV107Flags, CapabilityVersion,
        };

        let advertised = advertised_capabilities(graphics_pipeline_without_h264());

        let versions: Vec<_> = advertised.iter().map(CapabilitySet::version).collect();
        assert_eq!(
            versions,
            [
                CapabilityVersion::V10_7,
                CapabilityVersion::V10_6,
                CapabilityVersion::V10_5,
                CapabilityVersion::V10_4,
                CapabilityVersion::V10_3,
                CapabilityVersion::V10_2,
                CapabilityVersion::V10,
                CapabilityVersion::V8_1,
                CapabilityVersion::V8,
            ]
        );
        for capability in &advertised {
            let avc_off = match capability {
                CapabilitySet::V8 { .. } => true,
                CapabilitySet::V8_1 { flags } => !flags.contains(CapabilitiesV81Flags::AVC420_ENABLED),
                CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => {
                    flags.contains(CapabilitiesV10Flags::AVC_DISABLED)
                }
                CapabilitySet::V10_3 { flags } => flags.contains(CapabilitiesV103Flags::AVC_DISABLED),
                CapabilitySet::V10_4 { flags }
                | CapabilitySet::V10_5 { flags }
                | CapabilitySet::V10_6 { flags }
                | CapabilitySet::V10_6Err { flags } => flags.contains(CapabilitiesV104Flags::AVC_DISABLED),
                CapabilitySet::V10_7 { flags } => flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
                CapabilitySet::V10_1 | CapabilitySet::V12_1 { .. } | CapabilitySet::V12_2 { .. } => false,
            };
            assert!(avc_off, "{capability:?} leaves AVC on");
        }
    }

    // oracle: mutant version 12 sets advertised, whose confirmation turns on AVC the client cannot decode
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn without_h264_version_12_sets_are_left_out() {
        use ironrdp_egfx::pdu::Guid;

        let context = Guid::from_fields(
            0x6975_4bc2,
            0x6052,
            0x4a43,
            [0x92, 0x61, 0xbc, 0x80, 0x31, 0x0f, 0xa8, 0x29],
        );
        for capability in [
            CapabilitySet::V12_1 {
                global_context: context,
                local_context: context,
            },
            CapabilitySet::V12_2 {
                global_context: context,
                local_context: context,
            },
        ] {
            assert_eq!(without_avc(capability), None);
        }
    }

    // oracle: regression Windows Server 2025 mapped RemoteApp windows with MapSurfaceToScaledWindow whose target was
    // the surface's size, and the pipeline drew menus and dialogs stretched and cut off; spec MS-RDPEGFX §2.2.3.10 -
    // SCALEDMAP_DISABLE asks for unscaled maps.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn without_h264_version_10_7_asks_for_unscaled_surface_maps() {
        use ironrdp_egfx::pdu::CapabilitiesV107Flags;

        let advertised = advertised_capabilities(graphics_pipeline_without_h264());

        let v10_7 = advertised
            .iter()
            .find_map(|capability| match capability {
                CapabilitySet::V10_7 { flags } => Some(*flags),
                _ => None,
            })
            .expect("version 10.7 is offered");
        assert!(v10_7.contains(CapabilitiesV107Flags::SCALEDMAP_DISABLE), "{v10_7:?}");
    }

    // oracle: spec MS-RDPEGFX §2.2.3.10 - SCALEDMAP_DISABLE asks for unscaled maps, whatever the
    // AVC flags, so a client offering H.264 at version 10.7 needs it too
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn with_h264_version_10_7_asks_for_unscaled_surface_maps() {
        use ironrdp_egfx::pdu::CapabilitiesV107Flags;

        let capabilities = H264GraphicsPipelineHandler.capabilities();
        let defaults = NoopGraphicsPipelineHandler.capabilities();

        assert_eq!(capabilities.len(), defaults.len(), "{capabilities:?}");
        let v10_7 = capabilities
            .iter()
            .find_map(|capability| match capability {
                CapabilitySet::V10_7 { flags } => Some(*flags),
                _ => None,
            })
            .expect("version 10.7 is offered");
        assert!(v10_7.contains(CapabilitiesV107Flags::SCALEDMAP_DISABLE), "{v10_7:?}");
        assert!(!v10_7.contains(CapabilitiesV107Flags::AVC_DISABLED), "{v10_7:?}");
    }

    // Test helpers
    fn create_test_input_channel() -> (
        mpsc::UnboundedSender<RdpInputEvent>,
        mpsc::UnboundedReceiver<RdpInputEvent>,
    ) {
        mpsc::unbounded()
    }

    fn rdcleanpath_framed(response: &[u8]) -> ironrdp_futures::LocalFuturesFramed<Cursor<Vec<u8>>> {
        ironrdp_futures::LocalFuturesFramed::new_with_leftover(Cursor::new(Vec::new()), BytesMut::from(response))
    }

    fn connector_config(legacy_graphics: bool, security: SecurityConfig) -> connector::Config {
        build_config(
            Logon::default(),
            "ironrdp-web-test".to_owned(),
            DesktopSize {
                width: DEFAULT_WIDTH,
                height: DEFAULT_HEIGHT,
            },
            legacy_graphics,
            security,
        )
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn audio_capture_is_advertised_only_with_a_callback() {
        let mut config = connector_config(
            false,
            SecurityConfig {
                enable_credssp: true,
                enable_standard_rdp_security: false,
            },
        );

        assert!(crate::audio_input::redirect_microphone(&mut config, None).is_none());
        assert!(!config.enable_audio_capture);

        let callback = JsValue::UNDEFINED.unchecked_into::<js_sys::Function>();
        assert!(crate::audio_input::redirect_microphone(&mut config, Some(&callback)).is_some());
        assert!(config.enable_audio_capture);
    }

    fn rdcleanpath_response(protocol: ironrdp::pdu::nego::SecurityProtocol) -> Vec<u8> {
        let x224_response = ironrdp_core::encode_vec(&ironrdp::pdu::x224::X224(
            ironrdp::pdu::nego::ConnectionConfirm::Response {
                flags: ironrdp::pdu::nego::ResponseFlags::empty(),
                protocol,
            },
        ))
        .expect("encode X.224 connection response");

        ironrdp_rdcleanpath::RDCleanPathPdu::new_response(
            "127.0.0.1".to_owned(),
            x224_response,
            core::iter::empty::<Vec<u8>>(),
        )
        .expect("build RDCleanPath response")
        .to_der()
        .expect("encode RDCleanPath response")
    }

    fn rdcleanpath_connect_params() -> RDCleanPathConnectParams {
        RDCleanPathConnectParams {
            server_name: connector::ServerName::from("rdp.example.test"),
            destination: "rdp.example.test".to_owned(),
            proxy_auth_token: "test-token".to_owned(),
            pcb: None,
            vmconnect: None,
            kerberos_config: None,
        }
    }

    fn audio_test_connector(audio: bool, printer: bool) -> ClientConnector {
        let (tx, _rx) = mpsc::unbounded();
        let mut connector = ClientConnector::new(
            connector_config(
                false,
                SecurityConfig {
                    enable_credssp: true,
                    enable_standard_rdp_security: false,
                },
            ),
            core::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 33899)),
        );
        attach_audio_and_printer_channels(
            &mut connector,
            audio.then(|| crate::audio::WasmAudioBackend::new(tx.clone(), false)),
            printer.then(|| WasmPrinterBackend::new(crate::printer::WasmPrinterMessageProxy::new(tx.clone()))),
            vec![
                RdpdrPrinter::new(7, "Test printer".to_owned(), DEFAULT_PRINTER_DRIVER_NAME.to_owned())
                    .with_default(true),
            ],
            None,
            "ironrdp-web-test".to_owned(),
        );
        connector
    }

    fn assert_audio_and_device_channels(connector: &ClientConnector) {
        let channels: Vec<_> = connector
            .static_channels
            .values()
            .map(|channel| channel.channel_name())
            .collect();
        assert_eq!(channels.len(), 2, "unexpected channels: {channels:?}");
        assert!(channels.contains(&Rdpsnd::NAME), "missing RDPSND: {channels:?}");
        assert!(channels.contains(&Rdpdr::NAME), "missing RDPDR: {channels:?}");
    }

    fn audio_test_format() -> ironrdp::rdpsnd::pdu::AudioFormat {
        ironrdp::rdpsnd::pdu::AudioFormat {
            format: ironrdp::rdpsnd::pdu::WaveFormat::PCM,
            n_channels: 2,
            n_samples_per_sec: 48_000,
            n_avg_bytes_per_sec: 192_000,
            n_block_align: 4,
            bits_per_sample: 16,
            data: None,
        }
    }

    fn negotiate_audio_formats(connector: &mut ClientConnector) -> Vec<ironrdp::rdpsnd::pdu::AudioFormat> {
        use ironrdp::rdpsnd::pdu;
        use ironrdp_core::{decode, encode_vec};
        use ironrdp_svc::SvcProcessor as _;

        let rdpsnd = connector
            .get_static_channel_processor_mut::<Rdpsnd>()
            .expect("RDPSND attached");
        let response = rdpsnd
            .process(
                &encode_vec(&pdu::ServerAudioOutputPdu::AudioFormat(pdu::ServerAudioFormatPdu {
                    version: pdu::Version::V8,
                    formats: vec![audio_test_format()],
                }))
                .expect("encode server formats"),
            )
            .expect("negotiate audio formats");
        let encoded = response[0].encode_unframed_pdu().expect("encode client formats");
        let pdu::ClientAudioOutputPdu::AudioFormat(reply) = decode(&encoded).expect("decode client formats") else {
            panic!("expected client audio formats");
        };
        reply.formats
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn no_audio_or_printer_attaches_neither_channel() {
        // oracle: mutant attaching redirection channels when both features are disabled.
        let connector = audio_test_connector(false, false);
        assert_eq!(connector.static_channels.values().count(), 0);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn audio_only_attaches_device_less_rdpdr() {
        // oracle: spec MS-RDPEA Appendix A<1> requires RDPDR advertisement for Windows audio.
        // oracle: mutant replacing the playback backend with a no-op or enabling a printer.
        let mut connector = audio_test_connector(true, false);
        assert_audio_and_device_channels(&connector);
        let rdpdr = connector
            .get_static_channel_processor::<Rdpdr>()
            .expect("RDPDR attached");
        assert!(rdpdr.downcast_backend::<ironrdp::rdpdr::NoopRdpdrBackend>().is_some());
        assert_eq!(negotiate_audio_formats(&mut connector), [audio_test_format()]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn printer_only_attaches_noop_audio() {
        // oracle: spec MS-RDPEFS Appendix A<1> requires RDPSND advertisement for Windows RDPDR.
        // oracle: mutant enabling playback without its callback or discarding the printer backend.
        let mut connector = audio_test_connector(false, true);
        assert_audio_and_device_channels(&connector);
        let rdpdr = connector
            .get_static_channel_processor::<Rdpdr>()
            .expect("RDPDR attached");
        assert!(
            rdpdr
                .downcast_backend::<WasmRdpdrBackend>()
                .is_some_and(|backend| backend.printer().is_some())
        );
        assert_eq!(negotiate_audio_formats(&mut connector), []);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn audio_and_printer_channels_preserve_both_backends() {
        // oracle: spec MS-RDPEA and MS-RDPEFS Appendix A<1> require both channel advertisements.
        // oracle: mutant replacing playback with the printer's no-op RDPSND or discarding the printer.
        let mut connector = audio_test_connector(true, true);
        assert_audio_and_device_channels(&connector);
        let rdpdr = connector
            .get_static_channel_processor::<Rdpdr>()
            .expect("RDPDR attached");
        assert!(
            rdpdr
                .downcast_backend::<WasmRdpdrBackend>()
                .is_some_and(|backend| backend.printer().is_some())
        );
        assert_eq!(negotiate_audio_formats(&mut connector), [audio_test_format()]);
    }

    fn spec(name: &str, device_id: Option<u32>, is_default: bool) -> PrinterSpec {
        PrinterSpec {
            name: name.to_owned(),
            driver_name: None,
            device_id,
            is_default,
            network: false,
        }
    }

    fn validation_error(specs: &[PrinterSpec]) -> String {
        validate_printers(specs).expect_err("rejected").to_string()
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn redirected_printers_fill_free_device_ids_from_two() {
        // oracle: spec MS-RDPEFS 2.2.1.3 device IDs are unique per RDPDR channel.
        // oracle: doc web-client/iron-remote-desktop-rdp/README.md missing IDs are the lowest free from 2 up.
        let printers = redirected_printers(
            vec![
                spec("A", None, false),
                spec("B", Some(3), false),
                spec("C", None, false),
                spec("D", Some(2), false),
            ],
            "Driver",
            &[],
        );
        let ids: Vec<u32> = printers.iter().map(RdpdrPrinter::device_id).collect();
        assert_eq!(ids, [4, 3, 5, 2]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn redirected_printers_skip_drive_device_ids() {
        // oracle: spec MS-RDPEFS 2.2.1.3 device IDs are unique per RDPDR channel, drives included.
        let printers = redirected_printers(vec![spec("A", None, false), spec("B", None, false)], "Driver", &[2, 4]);
        let ids: Vec<u32> = printers.iter().map(RdpdrPrinter::device_id).collect();
        assert_eq!(ids, [3, 5]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn drives_with_a_shared_device_id_or_an_empty_name_are_rejected() {
        // oracle: spec MS-RDPEFS §2.2.1.3 device IDs are unique per RDPDR channel.
        let drive = |device_id, name: &str| DriveSpec {
            device_id,
            name: name.to_owned(),
        };
        assert!(validate_drives(&[drive(1, "A"), drive(1, "B")]).is_err());
        assert!(validate_drive(&drive(1, "")).is_err());
        assert!(validate_drives(&[drive(1, "A"), drive(2, "A")]).is_ok());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn drives_attach_rdpdr_with_the_combined_backend() {
        // oracle: spec MS-RDPEFS 3.1.5.1.6 drives are announced with the drive hotplug capability.
        let (tx, _rx) = mpsc::unbounded();
        let mut connector = ClientConnector::new(
            connector_config(
                false,
                SecurityConfig {
                    enable_credssp: true,
                    enable_standard_rdp_security: false,
                },
            ),
            core::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 33899)),
        );
        let drive = WasmDriveBackend::new(
            vec![DriveSpec {
                device_id: 100,
                name: "Work".to_owned(),
            }],
            WasmDriveProxy::new(tx),
        );
        attach_audio_and_printer_channels(&mut connector, None, None, Vec::new(), Some(drive), "test".to_owned());
        assert_audio_and_device_channels(&connector);
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        assert!(rdpdr.drive_hotplug_available());
        let backend = rdpdr
            .downcast_backend_mut::<WasmRdpdrBackend>()
            .expect("combined backend");
        assert!(backend.printer().is_none());
        assert!(backend.drive_mut().is_some_and(|drive| drive.has_drive(100)));
    }

    /// A connector with the session's RDPDR channel for printer 7, whose backends report to the receiver.
    /// `drives` gives the drive backend and the drives it announces at connect; `None` leaves drive redirection off.
    fn device_connector(drives: Option<Vec<DriveSpec>>) -> (ClientConnector, mpsc::UnboundedReceiver<RdpInputEvent>) {
        let (tx, rx) = mpsc::unbounded();
        let mut connector = ClientConnector::new(
            connector_config(
                false,
                SecurityConfig {
                    enable_credssp: true,
                    enable_standard_rdp_security: false,
                },
            ),
            core::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 33899)),
        );
        let drive_backend = drives.map(|drives| WasmDriveBackend::new(drives, WasmDriveProxy::new(tx.clone())));
        attach_audio_and_printer_channels(
            &mut connector,
            None,
            Some(WasmPrinterBackend::new(crate::printer::WasmPrinterMessageProxy::new(
                tx,
            ))),
            vec![
                RdpdrPrinter::new(7, "Test printer".to_owned(), DEFAULT_PRINTER_DRIVER_NAME.to_owned())
                    .with_default(true),
            ],
            drive_backend,
            "test".to_owned(),
        );
        (connector, rx)
    }

    fn server_pdu(rdpdr: &mut Rdpdr, pdu: &ironrdp::rdpdr::pdu::RdpdrPdu) -> Vec<SvcMessage> {
        use ironrdp_svc::SvcProcessor as _;

        rdpdr
            .process(&ironrdp_core::encode_vec(pdu).expect("encode server PDU"))
            .expect("process server PDU")
    }

    /// Runs the channel's initialization as Windows does, to the user's logon; returns what the client sent.
    fn log_on(rdpdr: &mut Rdpdr) -> Vec<SvcMessage> {
        use ironrdp::rdpdr::pdu::RdpdrPdu;
        use ironrdp::rdpdr::pdu::efs::{
            CapabilityMessage, CoreCapability, CoreCapabilityKind, VERSION_MINOR_12, VersionAndIdPdu,
            VersionAndIdPduKind,
        };

        let version = |kind| {
            RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                version_major: 1,
                version_minor: VERSION_MINOR_12,
                client_id: 3,
                kind,
            })
        };
        let mut sent = server_pdu(rdpdr, &version(VersionAndIdPduKind::ServerAnnounceRequest));
        sent.extend(server_pdu(
            rdpdr,
            &RdpdrPdu::CoreCapability(CoreCapability {
                capabilities: vec![
                    CapabilityMessage::new_general(0),
                    CapabilityMessage::new_printer(),
                    CapabilityMessage::new_drive(),
                ],
                kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
            }),
        ));
        sent.extend(server_pdu(rdpdr, &version(VersionAndIdPduKind::ServerClientIdConfirm)));
        sent.extend(server_pdu(rdpdr, &RdpdrPdu::UserLoggedon));
        sent
    }

    fn answer_announce(
        rdpdr: &mut Rdpdr,
        device_id: u32,
        result_code: ironrdp::rdpdr::pdu::efs::NtStatus,
    ) -> Vec<SvcMessage> {
        server_pdu(
            rdpdr,
            &ironrdp::rdpdr::pdu::RdpdrPdu::ServerDeviceAnnounceResponse(
                ironrdp::rdpdr::pdu::efs::ServerDeviceAnnounceResponse { device_id, result_code },
            ),
        )
    }

    /// A device list the client sent, with its devices' IDs.
    #[derive(Debug, PartialEq)]
    enum DeviceList {
        Announce(Vec<u32>),
        Remove(Vec<u32>),
    }

    /// A device list the client sent, or a Device I/O Response by its CompletionId and IoStatus.
    #[derive(Debug, PartialEq)]
    enum Sent {
        List(DeviceList),
        Completion(u32, u32),
    }

    /// The device lists and Device I/O Responses among `messages`, in order.
    fn sent(messages: &[SvcMessage]) -> Vec<Sent> {
        use ironrdp::rdpdr::pdu::efs::{ClientDeviceListAnnounce, ClientDeviceListRemove, DeviceAnnounceHeader};
        use ironrdp::rdpdr::pdu::{PacketId, SharedHeader};

        messages
            .iter()
            .filter_map(|message| {
                let pdu = message.encode_unframed_pdu().expect("encode PDU");
                let mut src = ironrdp_core::ReadCursor::new(&pdu);
                match SharedHeader::decode(&mut src).expect("decode header").packet_id {
                    PacketId::CoreDevicelistAnnounce => {
                        let list = ClientDeviceListAnnounce::decode(&mut src).expect("decode announcement");
                        Some(Sent::List(DeviceList::Announce(
                            list.device_list.iter().map(DeviceAnnounceHeader::device_id).collect(),
                        )))
                    }
                    PacketId::CoreDevicelistRemove => Some(Sent::List(DeviceList::Remove(
                        ClientDeviceListRemove::decode(&mut src)
                            .expect("decode removal")
                            .device_list,
                    ))),
                    // MS-RDPEFS 2.2.1.5: the header, DeviceId, CompletionId and IoStatus.
                    PacketId::CoreDeviceIoCompletion => {
                        let word = |at: usize| u32::from_le_bytes(pdu[at..at + 4].try_into().expect("four bytes"));
                        Some(Sent::Completion(word(8), word(12)))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// The device lists among `messages`, in order.
    fn device_lists(messages: &[SvcMessage]) -> Vec<DeviceList> {
        sent(messages)
            .into_iter()
            .filter_map(|sent| match sent {
                Sent::List(list) => Some(list),
                Sent::Completion(..) => None,
            })
            .collect()
    }

    /// The `announced` notifications JavaScript was sent, as (device ID, accepted, NTSTATUS).
    fn announcements(rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>) -> Vec<(u32, bool, u32)> {
        let mut seen = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let RdpInputEvent::DriveRequest(crate::drive::DriveRequest {
                device_id,
                op: crate::drive::DriveOp::Announced { accepted, result_code },
                ..
            }) = event
            {
                seen.push((device_id, accepted, result_code));
            }
        }
        seen
    }

    fn thesis(device_id: u32) -> DriveSpec {
        DriveSpec {
            device_id,
            name: "Thesis".to_owned(),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_drive_added_during_the_session_is_announced_answered_and_removed() {
        // oracle: spec MS-RDPEFS §3.2.5.1.9 (a later announcement holds only devices not announced before) and §3.2.5.2.2 (a removal withdraws an announced drive).
        use ironrdp::rdpdr::pdu::efs::NtStatus;

        let (mut connector, mut rx) = device_connector(Some(Vec::new()));
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        assert!(
            rdpdr.drive_hotplug_available(),
            "drive redirection is on with no drive yet"
        );
        assert_eq!(
            device_lists(&log_on(rdpdr)).last(),
            Some(&DeviceList::Announce(vec![7])),
            "the printer alone"
        );
        answer_announce(rdpdr, 7, NtStatus::SUCCESS);

        let added = change_drive(rdpdr, DriveChange::Add(thesis(1000)));
        assert_eq!(device_lists(&added), [DeviceList::Announce(vec![1000])]);
        let announcement = added[0].encode_unframed_pdu().expect("encode announcement");
        assert!(
            announcement.ends_with(b"Thesis\0"),
            "the drive is announced by its name"
        );

        answer_announce(rdpdr, 1000, NtStatus::SUCCESS);
        assert_eq!(
            announcements(&mut rx),
            [(1000, true, 0)],
            "the answer reaches JavaScript"
        );

        // oracle: intent crates/ironrdp-web/INTENT.md §removal
        assert!(change_drive(rdpdr, DriveChange::Remove(4242)).is_empty());
        let removed = change_drive(rdpdr, DriveChange::Remove(1000));
        assert_eq!(device_lists(&removed), [DeviceList::Remove(vec![1000])]);
        assert!(!drive_backend(rdpdr).expect("drive backend").has_drive(1000));
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_removed_drives_device_id_is_free_once_the_channel_removes_it() {
        // oracle: intent crates/ironrdp-web/INTENT.md §removal
        use ironrdp::rdpdr::pdu::efs::NtStatus;

        let (mut connector, mut rx) = device_connector(Some(Vec::new()));
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        log_on(rdpdr);
        answer_announce(rdpdr, 7, NtStatus::SUCCESS);
        change_drive(rdpdr, DriveChange::Add(thesis(1000)));
        let notes = || DriveSpec {
            device_id: 1000,
            name: "Notes".to_owned(),
        };

        // The server has not answered the announcement, so the channel holds the removal.
        assert!(change_drive(rdpdr, DriveChange::Remove(1000)).is_empty());
        assert!(change_drive(rdpdr, DriveChange::Add(notes())).is_empty());
        let removed = answer_announce(rdpdr, 1000, NtStatus::SUCCESS);
        assert_eq!(device_lists(&removed), [DeviceList::Remove(vec![1000])]);
        // oracle: intent crates/ironrdp-web/INTENT.md §announcement-answers
        assert_eq!(
            announcements(&mut rx),
            [(1000, false, u32::from(NtStatus::UNSUCCESSFUL)), (1000, true, 0)],
            "the addition refused, then the answer to the first announcement"
        );

        let added = change_drive(rdpdr, DriveChange::Add(notes()));
        assert_eq!(device_lists(&added), [DeviceList::Announce(vec![1000])]);
        let announcement = added[0].encode_unframed_pdu().expect("encode announcement");
        assert!(announcement.ends_with(b"Notes\0"));
    }

    /// A three-byte read on file 5 of the drive `device_id`.
    fn read_on(device_id: u32, completion_id: u32) -> ironrdp::rdpdr::pdu::efs::ServerDriveIoRequest {
        use ironrdp::rdpdr::pdu::efs::{
            DeviceIoRequest, DeviceReadRequest, MajorFunction, MinorFunction, ServerDriveIoRequest,
        };

        ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: DeviceIoRequest {
                device_id,
                file_id: 5,
                completion_id,
                major_function: MajorFunction::Read,
                minor_function: MinorFunction::from(0),
            },
            length: 3,
            offset: 0,
        })
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_drive_withdrawn_before_a_channel_reset_is_not_announced_again() {
        // oracle: intent crates/ironrdp-web/INTENT.md §removal
        use ironrdp::rdpdr::pdu::RdpdrPdu;
        use ironrdp::rdpdr::pdu::efs::{NtStatus, VERSION_MINOR_12, VersionAndIdPdu, VersionAndIdPduKind};

        let (mut connector, _rx) = device_connector(Some(vec![thesis(1000), thesis(1001)]));
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        log_on(rdpdr);
        for device_id in [7, 1000, 1001] {
            answer_announce(rdpdr, device_id, NtStatus::SUCCESS);
        }
        // A read on the other drive waits for JavaScript, so the removed drive's cancellation, and its removal, wait too.
        let drive = drive_backend(rdpdr).expect("drive backend");
        for (device_id, completion_id) in [(1001, 1), (1000, 2)] {
            drive.handle(read_on(device_id, completion_id)).expect("read");
        }
        assert!(change_drive(rdpdr, DriveChange::Remove(1000)).is_empty());

        server_pdu(
            rdpdr,
            &RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                version_major: 1,
                version_minor: VERSION_MINOR_12,
                client_id: 3,
                kind: VersionAndIdPduKind::ServerAnnounceRequest,
            }),
        );
        // The session runs this after every frame, so the reset's frame frees the removal before the handshake goes on.
        assert!(
            remove_departed_drives(rdpdr).is_empty(),
            "nothing to tell a restarted channel"
        );
        let Some(DeviceList::Announce(mut announced)) = device_lists(&log_on(rdpdr)).pop() else {
            panic!("the devices are announced again");
        };
        announced.sort_unstable();
        assert_eq!(announced, [7, 1001]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_drive_added_before_logon_is_announced_with_the_other_devices() {
        // oracle: intent crates/ironrdp-web/INTENT.md §adding-before-logon
        let (mut connector, _rx) = device_connector(Some(Vec::new()));
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        assert!(change_drive(rdpdr, DriveChange::Add(thesis(1000))).is_empty());
        assert_eq!(
            device_lists(&log_on(rdpdr)).last(),
            Some(&DeviceList::Announce(vec![7, 1000]))
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_rejected_drive_is_reported_to_javascript_and_withdrawn() {
        // oracle: spec MS-RDPEFS §2.2.2.1 (a nonzero ResultCode rejects the device).
        use ironrdp::rdpdr::pdu::efs::NtStatus;

        let (mut connector, mut rx) = device_connector(Some(Vec::new()));
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        log_on(rdpdr);
        change_drive(rdpdr, DriveChange::Add(thesis(1000)));

        let withdrawn = answer_announce(rdpdr, 1000, NtStatus::ACCESS_DENIED);
        assert_eq!(device_lists(&withdrawn), [DeviceList::Remove(vec![1000])]);
        assert_eq!(
            announcements(&mut rx),
            [(1000, false, u32::from(NtStatus::ACCESS_DENIED))]
        );

        // oracle: mutant a rejected drive kept in the backend, so its device ID cannot be added again.
        let added = change_drive(rdpdr, DriveChange::Add(thesis(1000)));
        assert_eq!(device_lists(&added), [DeviceList::Announce(vec![1000])]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_removed_drives_removal_follows_its_cancellations() {
        // oracle: spec MS-RDPEFS §3.1.5.2 (an answer for a removed device ends the channel, so the removal follows the drive's last answer).
        use ironrdp::rdpdr::pdu::efs::NtStatus;

        let (mut connector, mut rx) = device_connector(Some(vec![thesis(1000), thesis(1001)]));
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        log_on(rdpdr);
        for device_id in [7, 1000, 1001] {
            answer_announce(rdpdr, device_id, NtStatus::SUCCESS);
        }
        let drive = drive_backend(rdpdr).expect("drive backend");
        drive.handle(read_on(1001, 1)).expect("first read");
        drive.handle(read_on(1000, 2)).expect("second read");
        let first = core::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                RdpInputEvent::DriveRequest(request) if request.device_id == 1001 && request.id != 0 => {
                    Some(request.id)
                }
                _ => None,
            })
            .expect("the first read reaches JavaScript");

        // oracle: mutant a cancellation sent ahead of an earlier request's completion.
        assert!(change_drive(rdpdr, DriveChange::Remove(1000)).is_empty());
        let answered = complete_drive_reply(
            rdpdr,
            DriveReply {
                id: first,
                data: vec![1, 2, 3],
                ..DriveReply::default()
            },
        );
        // oracle: mutant a cancellation answered with a status other than STATUS_CANCELLED.
        assert_eq!(
            sent(&answered),
            [
                Sent::Completion(1, 0),
                Sent::Completion(2, u32::from(NtStatus::CANCELLED)),
                Sent::List(DeviceList::Remove(vec![1000])),
            ]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn the_printers_answer_goes_to_the_printer_and_a_removed_drives_to_javascript() {
        // oracle: intent crates/ironrdp-web/INTENT.md §announcement-answers
        use ironrdp::rdpdr::pdu::efs::NtStatus;

        let (mut connector, mut rx) = device_connector(Some(Vec::new()));
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        log_on(rdpdr);
        announcements(&mut rx);
        answer_announce(rdpdr, 7, NtStatus::SUCCESS);
        assert!(
            matches!(rx.try_recv(), Ok(RdpInputEvent::Printer(_))),
            "the printer's answer goes to the printer"
        );

        // A drive removed before the server answered is withdrawn once it answers, and the answer still reaches JavaScript.
        change_drive(rdpdr, DriveChange::Add(thesis(1000)));
        assert!(change_drive(rdpdr, DriveChange::Remove(1000)).is_empty());
        let removed = answer_announce(rdpdr, 1000, NtStatus::SUCCESS);
        assert_eq!(device_lists(&removed), [DeviceList::Remove(vec![1000])]);
        assert_eq!(announcements(&mut rx), [(1000, true, 0)]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_drive_that_cannot_be_added_is_reported_as_never_announced() {
        // oracle: spec MS-RDPEFS §2.2.1.3 (device IDs are unique on the channel, printers included).
        use ironrdp::rdpdr::pdu::efs::NtStatus;

        let (mut connector, mut rx) = device_connector(Some(vec![thesis(1000)]));
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        log_on(rdpdr);
        announcements(&mut rx);

        assert!(
            change_drive(rdpdr, DriveChange::Add(thesis(7))).is_empty(),
            "the printer's device ID"
        );
        assert!(
            change_drive(rdpdr, DriveChange::Add(thesis(1000))).is_empty(),
            "a drive already added"
        );
        let unsuccessful = u32::from(NtStatus::UNSUCCESSFUL);
        // oracle: intent crates/ironrdp-web/INTENT.md §announcement-answers
        assert_eq!(
            announcements(&mut rx),
            [(7, false, unsuccessful), (1000, false, unsuccessful)]
        );
        let drive = drive_backend(rdpdr).expect("drive backend");
        assert!(!drive.has_drive(7));
        assert!(drive.has_drive(1000), "the drive already added stays");
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_session_without_a_drive_callback_takes_no_drives() {
        // oracle: intent crates/ironrdp-web/INTENT.md §drive-callback
        let (mut connector, _rx) = device_connector(None);
        let rdpdr = connector
            .get_static_channel_processor_mut::<Rdpdr>()
            .expect("RDPDR attached");
        assert!(!rdpdr.drive_hotplug_available());
        assert!(change_drive(rdpdr, DriveChange::Add(thesis(1000))).is_empty());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn printers_may_not_share_a_drive_device_id() {
        // oracle: spec MS-RDPEFS 2.2.1.3 device IDs are unique per RDPDR channel, drives included.
        let error = session_printers(Some(Ok(vec![spec("A", Some(7), false)])), None, None, None, &[7])
            .expect_err("rejected")
            .to_string();
        assert_eq!(error, "a printer and a drive have the same deviceId");
        assert!(session_printers(None, None, Some(7), None, &[7]).is_err());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn redirected_printers_keep_the_marked_default() {
        // oracle: spec MS-RDPEPC 2.2.2.1 at most one printer carries the default flag.
        let chosen = redirected_printers(vec![spec("A", None, false), spec("B", None, true)], "Driver", &[]);
        assert_eq!(
            chosen.iter().map(RdpdrPrinter::is_default).collect::<Vec<_>>(),
            [false, true]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn redirected_printers_default_to_the_first_when_none_is_marked() {
        // oracle: doc web-client/iron-remote-desktop-rdp/README.md the first printer is the default
        // when none is marked `isDefault`.
        let first = redirected_printers(vec![spec("A", None, false), spec("B", None, false)], "Driver", &[]);
        assert_eq!(
            first.iter().map(RdpdrPrinter::is_default).collect::<Vec<_>>(),
            [true, false]
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn redirected_printers_use_the_given_driver_and_network_flag() {
        // oracle: doc RedirectedPrinter in web-client/iron-remote-desktop-rdp/src/extensions.ts
        // passes driverName and network through, and the chosen driver is announced as explicit
        // so a cached host entry cannot replace it.
        let mut printer = spec("Office", None, false);
        printer.driver_name = Some("HP Universal Printing PCL 6".to_owned());
        let printers = redirected_printers(vec![printer], "Fallback", &[]);
        assert_eq!(printers[0].driver_name(), "HP Universal Printing PCL 6");
        assert!(!printers[0].network());
        assert!(printers[0].explicit_driver());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn printers_without_a_driver_use_printer_driver_name() {
        // oracle: doc RedirectedPrinter.driverName in web-client/iron-remote-desktop-rdp/src/extensions.ts
        // defaults to the same driver as printerDriverName.
        let printers = session_printers(
            Some(Ok(vec![spec("A", None, false)])),
            None,
            None,
            Some("Chosen Driver".to_owned()),
            &[],
        )
        .unwrap();
        assert_eq!(printers[0].driver_name(), "Chosen Driver");
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn printers_without_any_driver_use_the_platform_default() {
        // oracle: regression printers() without printerDriverName keeps the platform default driver.
        let printers = session_printers(Some(Ok(vec![spec("A", None, false)])), None, None, None, &[]).unwrap();
        assert_eq!(printers[0].driver_name(), default_printer_driver_name());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn single_printer_is_used_without_the_printers_extension() {
        // oracle: regression the printerName/printerDeviceId/printerDriverName extensions keep working.
        let printers = session_printers(
            None,
            Some("Solo".to_owned()),
            Some(7),
            Some("Solo Driver".to_owned()),
            &[],
        )
        .unwrap();
        assert_eq!(printers.len(), 1);
        assert_eq!(printers[0].name(), "Solo");
        assert_eq!(printers[0].device_id(), 7);
        assert_eq!(printers[0].driver_name(), "Solo Driver");
        assert!(printers[0].is_default());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn invalid_printers_extension_fails_the_connection() {
        // oracle: mutant ignoring a rejected printers extension and announcing the single printer instead.
        let error = session_printers(
            Some(Err("duplicate printer name \"A\"".to_owned())),
            None,
            None,
            None,
            &[],
        )
        .expect_err("rejected")
        .to_string();
        assert_eq!(error, "invalid printers extension: duplicate printer name \"A\"");
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn validate_printers_rejects_a_duplicate_name() {
        // oracle: mutant dropping the name check, which would announce two queues with one name.
        assert_eq!(
            validation_error(&[spec("A", None, false), spec("A", None, false)]),
            "duplicate printer name \"A\""
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn validate_printers_rejects_a_duplicate_device_id() {
        // oracle: spec MS-RDPEFS 2.2.1.3 device IDs are unique per RDPDR channel.
        assert_eq!(
            validation_error(&[spec("A", Some(5), false), spec("B", Some(5), false)]),
            "duplicate printer deviceId"
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn validate_printers_rejects_an_empty_name() {
        // oracle: mutant accepting an empty queue name.
        assert_eq!(
            validation_error(&[spec("", None, false)]),
            "printer names must not be empty"
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn validate_printers_rejects_an_empty_list() {
        // oracle: doc web-client/iron-remote-desktop-rdp/README.md printers([]) is an error; leave the
        // extension out for the single default printer.
        assert!(validation_error(&[]).starts_with("printers must not be empty"));
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn validate_printers_rejects_two_defaults() {
        // oracle: spec MS-RDPEPC 2.2.2.1 at most one printer carries the default flag.
        assert_eq!(
            validation_error(&[spec("A", None, true), spec("B", None, true)]),
            "at most one printer may be the default"
        );
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn validate_printers_accepts_distinct_printers() {
        // oracle: mutant rejecting every list with more than one printer.
        validate_printers(&[spec("A", None, false), spec("B", None, false), spec("C", Some(9), true)]).unwrap();
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn rdpdr_device_id_accepts_only_non_zero_u32_integers() {
        // oracle: spec MS-RDPEFS §2.2.1.3 DeviceId is a 32-bit unsigned integer; 0 is never assigned.
        assert_eq!(rdpdr_device_id(1.0, "printer").unwrap(), 1);
        assert_eq!(rdpdr_device_id(f64::from(u32::MAX), "drive").unwrap(), u32::MAX);
        for invalid in [0.0, -1.0, 2.5, f64::from(u32::MAX) + 1.0, f64::NAN, f64::INFINITY] {
            assert!(rdpdr_device_id(invalid, "printer").is_err(), "{invalid} accepted");
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn the_drive_extensions_read_the_shapes_javascript_sends() {
        // oracle: mutant the keys read drifting from what web-client/iron-remote-desktop-rdp/src/extensions.ts sends
        // (`add_drive` with `{ deviceId, name }`, `remove_drive` with `{ deviceId }`), or a mistyped key read as another value.
        let json = |text: &str| js_sys::JSON::parse(text).expect("valid JSON");

        let spec = parse_drive(json(r#"{"deviceId":1000,"name":"Thesis"}"#)).unwrap();
        assert_eq!((spec.device_id, spec.name.as_str()), (1000, "Thesis"));
        let removal = json(r#"{"deviceId":1000}"#).unchecked_into::<js_sys::Object>();
        assert_eq!(parse_drive_device_id(&removal).unwrap(), 1000);

        for text in [
            r#"{"deviceId":"1000","name":"Thesis"}"#,
            r#"{"deviceId":1000,"name":7}"#,
            r#"{"name":"Thesis"}"#,
        ] {
            assert!(parse_drive(json(text)).is_err(), "{text} accepted");
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn parse_json_printers(json: &str) -> anyhow::Result<Vec<PrinterSpec>> {
        parse_printers(js_sys::JSON::parse(json).expect("valid JSON"))
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn parse_printers_reads_every_field() {
        // oracle: doc RedirectedPrinter in web-client/iron-remote-desktop-rdp/src/extensions.ts.
        let specs = parse_json_printers(
            r#"[{"name":"A","driverName":"D","deviceId":7,"isDefault":true,"network":false},{"name":"B","driverName":"","deviceId":null}]"#,
        )
        .unwrap();
        assert_eq!(specs[0].name, "A");
        assert_eq!(specs[0].driver_name.as_deref(), Some("D"));
        assert_eq!(specs[0].device_id, Some(7));
        assert!(specs[0].is_default);
        assert!(!specs[0].network);
        assert_eq!(specs[1].driver_name, None);
        assert_eq!(specs[1].device_id, None);
        assert!(!specs[1].is_default);
        assert!(specs[1].network);
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn parse_printers_rejects_values_of_the_wrong_type() {
        // oracle: mutant silently replacing a mistyped property with its default.
        for (json, expected) in [
            (
                r#"[{"name":"A","deviceId":"3"}]"#,
                "printer `deviceId` has the wrong type",
            ),
            (
                r#"[{"name":"A","isDefault":"yes"}]"#,
                "printer `isDefault` has the wrong type",
            ),
            (r#"[{"name":"A","network":1}]"#, "printer `network` has the wrong type"),
            (
                r#"[{"name":"A","driverName":5}]"#,
                "printer `driverName` has the wrong type",
            ),
            (r#"[{"name":3}]"#, "printer `name` has the wrong type"),
            ("[{}]", "printer `name` is required"),
            (r#"[{"name":"A","deviceId":0}]"#, "invalid printer deviceId 0"),
            (r#"[{"name":"A","deviceId":1.5}]"#, "invalid printer deviceId 1.5"),
            (r#"["A"]"#, "expected printer objects"),
            (r#"{"name":"A"}"#, "expected an array"),
        ] {
            let error = parse_json_printers(json).expect_err(json).to_string();
            assert_eq!(error, expected, "{json}");
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn parse_printers_validates_the_list() {
        // oracle: mutant skipping validate_printers after parsing.
        assert!(parse_json_printers("[]").is_err());
        assert!(parse_json_printers(r#"[{"name":"A"},{"name":"A"}]"#).is_err());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn printer_driver_defaults_to_postscript_when_macos_version_is_unknown() {
        assert_eq!(
            printer_driver_name_for_macos_major_version(None),
            DEFAULT_PRINTER_DRIVER_NAME
        );
    }

    #[test]
    fn printer_driver_uses_pdf_for_macos_14_and_newer() {
        assert_eq!(
            printer_driver_name_for_macos_major_version(Some(13)),
            DEFAULT_PRINTER_DRIVER_NAME
        );
        assert_eq!(
            printer_driver_name_for_macos_major_version(Some(14)),
            MICROSOFT_PRINT_TO_PDF_DRIVER_NAME
        );
        assert_eq!(
            printer_driver_name_for_macos_major_version(Some(15)),
            MICROSOFT_PRINT_TO_PDF_DRIVER_NAME
        );
    }

    #[test]
    fn macos_major_version_is_parsed_from_user_agent() {
        assert_eq!(
            macos_major_version_from_user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 14_6_1) AppleWebKit/605.1.15"),
            Some(14)
        );
        assert_eq!(
            macos_major_version_from_user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36"),
            Some(10)
        );
        assert_eq!(
            macos_major_version_from_user_agent("Mozilla/5.0 (Windows NT 10.0)"),
            None
        );
    }

    #[test]
    fn standard_rdp_security_overrides_enhanced_security() {
        for (case, enable_credssp, enable_standard_rdp_security, expected_tls, expected_credssp) in [
            ("secure defaults", true, false, true, true),
            ("credssp disabled", false, false, true, false),
            ("standard RDP security", true, true, false, false),
        ] {
            let config = connector_config(
                false,
                SecurityConfig {
                    enable_credssp,
                    enable_standard_rdp_security,
                },
            );

            assert_eq!(config.enable_tls, expected_tls, "{case}");
            assert_eq!(config.enable_credssp, expected_credssp, "{case}");
        }
    }

    #[test]
    fn logon_reaches_the_connector_config() {
        // oracle: input the test chose; mutant dropping the logon credentials, domain, or AUTOLOGON before the connector sees them.
        let config = build_config(
            Logon {
                credentials: connector::Credentials::UsernamePassword {
                    username: "alice".to_owned(),
                    password: "secret".to_owned(),
                },
                domain: Some("CONTOSO".to_owned()),
                autologon: true,
                kdc_proxy_url: None,
            },
            "ironrdp-web-test".to_owned(),
            DesktopSize {
                width: DEFAULT_WIDTH,
                height: DEFAULT_HEIGHT,
            },
            false,
            SecurityConfig {
                enable_credssp: false,
                enable_standard_rdp_security: false,
            },
        );

        let connector::Credentials::UsernamePassword { username, password } = &config.credentials else {
            panic!("password credentials");
        };
        assert_eq!((username.as_str(), password.as_str()), ("alice", "secret"));
        assert_eq!(config.domain.as_deref(), Some("CONTOSO"));
        assert!(config.autologon);
    }

    #[test]
    fn graphics_config_tracks_legacy_graphics() {
        // The expected values pin the contract agreed for this change: legacy_graphics keeps
        // the pre-EGFX behavior as a compatibility escape hatch, and the WAN-friendly 16-bpp
        // lossy bitmap configuration carries the session when the server does not negotiate
        // the EGFX pipeline.
        for (case, legacy_graphics, gfx_protocol, color_depth, lossy_compression, codecs_empty) in [
            ("modern servers get the EGFX pipeline", false, true, 16, true, false),
            (
                "legacy graphics keeps the pre-EGFX behavior",
                true,
                false,
                32,
                false,
                true,
            ),
        ] {
            let config = connector_config(
                legacy_graphics,
                SecurityConfig {
                    enable_credssp: true,
                    enable_standard_rdp_security: false,
                },
            );
            let bitmap = config.bitmap.expect("bitmap config is always set");

            assert_eq!(config.support_dyn_vc_gfx_protocol, gfx_protocol, "{case}");
            assert_eq!(bitmap.color_depth, color_depth, "{case}");
            assert_eq!(bitmap.lossy_compression, lossy_compression, "{case}");
            assert_eq!(bitmap.codecs.0.is_empty(), codecs_empty, "{case}");
        }
    }

    #[test]
    fn canvas_resize_reports_unchanged_output_size() {
        let resized = canvas_resize((1280, 720), (1280, 720)).expect("an unchanged size is not an error");

        assert_eq!(resized, None);
    }

    #[test]
    fn canvas_resize_returns_the_new_dimensions() {
        // An EGFX ResetGraphics PDU resizes the output without a DeactivateAll sequence.
        let resized = canvas_resize((1280, 720), (1920, 1080)).expect("a non-zero size is not an error");

        assert_eq!(
            resized,
            Some((
                NonZeroU32::new(1920).expect("test dimensions are non-zero"),
                NonZeroU32::new(1080).expect("test dimensions are non-zero"),
            ))
        );
    }

    #[test]
    fn canvas_resize_rejects_a_zero_sized_output() {
        // A zero-sized canvas cannot be drawn to, so the resize must fail the session instead.
        assert!(canvas_resize((1280, 720), (0, 1080)).is_err());
        assert!(canvas_resize((1280, 720), (1920, 0)).is_err());
    }

    #[test]
    fn standard_rdp_security_accepts_empty_rdcleanpath_certificate_chain() {
        let response = rdcleanpath_response(ironrdp::pdu::nego::SecurityProtocol::empty());
        let mut framed = rdcleanpath_framed(&response);
        let mut connector = ClientConnector::new(
            connector_config(
                false,
                SecurityConfig {
                    enable_credssp: false,
                    enable_standard_rdp_security: true,
                },
            ),
            core::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 33899)),
        );
        let mut network_client = WasmNetworkClient;

        let (upgraded, server_public_key) = connect_rdcleanpath(
            &mut framed,
            &mut connector,
            &mut network_client,
            rdcleanpath_connect_params(),
        )
        .now_or_never()
        .expect("in-memory RDCleanPath I/O should be ready")
        .unwrap_or_else(|error| panic!("Standard RDP Security negotiation failed: {}", error.backtrace()));

        assert!(server_public_key.is_empty());
        let request_len = framed.get_inner().0.get_ref().len();
        assert_ne!(request_len, 0, "RDCleanPath request was sent");

        // The fixture intentionally has no MCS response. Reaching EOF only after a second
        // write proves finalization advanced past the no-op security upgrade and sent the
        // client's MCS Connect Initial without trying to perform TLS first.
        let finalize_result = ironrdp_futures::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut network_client,
            connector::ServerName::from("rdp.example.test"),
            server_public_key,
            None,
        )
        .now_or_never()
        .expect("in-memory finalization I/O should be ready");

        assert!(
            finalize_result.is_err(),
            "fixture should end while awaiting the MCS response"
        );
        let final_len = framed.get_inner().0.get_ref().len();
        assert!(
            final_len > request_len,
            "expected finalization to write more data: {final_len} <= {request_len}"
        );
    }

    #[test]
    fn enhanced_security_rejects_empty_rdcleanpath_certificate_chain() {
        let response = rdcleanpath_response(ironrdp::pdu::nego::SecurityProtocol::SSL);
        let mut framed = rdcleanpath_framed(&response);
        let mut connector = ClientConnector::new(
            connector_config(
                false,
                SecurityConfig {
                    enable_credssp: false,
                    enable_standard_rdp_security: false,
                },
            ),
            core::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 33899)),
        );
        let mut network_client = WasmNetworkClient;

        let error = match connect_rdcleanpath(
            &mut framed,
            &mut connector,
            &mut network_client,
            rdcleanpath_connect_params(),
        )
        .now_or_never()
        .expect("in-memory RDCleanPath I/O should be ready")
        {
            Ok(_) => panic!("enhanced security accepted a missing proxy certificate"),
            Err(error) => error,
        };

        assert!(
            error
                .backtrace()
                .contains("server cert chain missing from rdcleanpath response"),
            "unexpected error: {}",
            error.backtrace()
        );
    }

    #[test]
    fn rdcleanpath_error_exposes_error_code() {
        let response = ironrdp_rdcleanpath::RDCleanPathPdu {
            error: Some(ironrdp_rdcleanpath::RDCleanPathErr {
                error_code: ironrdp_rdcleanpath::EXPIRED_ERROR_CODE,
                http_status_code: Some(401),
                wsa_last_error: None,
                tls_alert_code: None,
            }),
            ..Default::default()
        }
        .to_der()
        .expect("encode RDCleanPath error");
        let mut framed = rdcleanpath_framed(&response);
        let mut connector = ClientConnector::new(
            connector_config(
                false,
                SecurityConfig {
                    enable_credssp: false,
                    enable_standard_rdp_security: false,
                },
            ),
            core::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 33899)),
        );
        let mut network_client = WasmNetworkClient;

        let error = match connect_rdcleanpath(
            &mut framed,
            &mut connector,
            &mut network_client,
            rdcleanpath_connect_params(),
        )
        .now_or_never()
        .expect("in-memory RDCleanPath I/O should be ready")
        {
            Ok(_) => panic!("RDCleanPath error accepted as a response"),
            Err(error) => error,
        };

        let details = error.rdcleanpath_details().expect("RDCleanPath error details");
        assert_eq!(details.error_code(), Some(ironrdp_rdcleanpath::EXPIRED_ERROR_CODE));
    }

    #[test]
    fn test_request_file_contents_parameter_marshalling() {
        let (tx, mut rx) = create_test_input_channel();

        // Send request with various parameters
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 123,
                index: 5,
                flags: FileContentsFlags::RANGE,
                position: 1024,
                size: 4096,
                clip_data_id: Some(42),
            },
        ))
        .unwrap();

        // Verify message parameters
        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id,
                index,
                flags,
                position,
                size,
                clip_data_id,
            })) => {
                assert_eq!(stream_id, 123);
                assert_eq!(index, 5);
                assert_eq!(flags, FileContentsFlags::RANGE);
                assert_eq!(position, 1024);
                assert_eq!(size, 4096);
                assert_eq!(clip_data_id, Some(42));
            }
            _ => panic!("Expected FileContentsRequestSend with correct parameters"),
        }
    }

    #[test]
    fn test_request_file_contents_size_flag() {
        let (tx, mut rx) = create_test_input_channel();

        // Send SIZE request
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 1,
                index: 0,
                flags: FileContentsFlags::SIZE,
                position: 0,
                size: 8,
                clip_data_id: Some(1),
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                flags, ..
            })) => {
                assert_eq!(flags, FileContentsFlags::SIZE);
            }
            _ => panic!("Expected SIZE request"),
        }
    }

    #[test]
    fn test_request_file_contents_without_clip_data_id() {
        let (tx, mut rx) = create_test_input_channel();

        // Send request without clip_data_id
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 10,
                index: 0,
                flags: FileContentsFlags::RANGE,
                position: 0,
                size: 1024,
                clip_data_id: None,
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                clip_data_id,
                ..
            })) => {
                assert_eq!(clip_data_id, None);
            }
            _ => panic!("Expected request without clip_data_id"),
        }
    }

    #[test]
    fn test_submit_file_contents_success_response() {
        let (tx, mut rx) = create_test_input_channel();

        let data = vec![1, 2, 3, 4, 5];
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsResponseSend {
                stream_id: 42,
                is_error: false,
                data: data.clone(),
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsResponseSend {
                stream_id,
                is_error,
                data: received_data,
            })) => {
                assert_eq!(stream_id, 42);
                assert!(!is_error);
                assert_eq!(received_data, data);
            }
            _ => panic!("Expected FileContentsResponseSend success"),
        }
    }

    #[test]
    fn test_submit_file_contents_error_response() {
        let (tx, mut rx) = create_test_input_channel();

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsResponseSend {
                stream_id: 99,
                is_error: true,
                data: vec![],
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsResponseSend {
                is_error,
                ..
            })) => {
                assert!(is_error);
            }
            _ => panic!("Expected error response"),
        }
    }

    #[test]
    fn test_submit_file_contents_size_response() {
        let (tx, mut rx) = create_test_input_channel();

        // 8-byte size response (little-endian)
        let size_data = vec![0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]; // 4096 bytes

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsResponseSend {
                stream_id: 1,
                is_error: false,
                data: size_data.clone(),
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsResponseSend {
                data, ..
            })) => {
                assert_eq!(data.len(), 8);
                assert_eq!(data, size_data);
            }
            _ => panic!("Expected size response"),
        }
    }

    #[test]
    fn test_initiate_file_copy_message() {
        let (tx, mut rx) = create_test_input_channel();

        let files = vec![
            FileMetadata {
                name: "file1.txt".to_owned(),
                path: None,
                size: 1024,
                last_modified: 1_700_000_000_000,
                is_directory: false,
            },
            FileMetadata {
                name: "file2.pdf".to_owned(),
                path: Some("docs".to_owned()),
                size: 2048,
                last_modified: 1_700_000_001_000,
                is_directory: false,
            },
        ];

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::InitiateFileCopy { files },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::InitiateFileCopy {
                files: received_files,
            })) => {
                assert_eq!(received_files.len(), 2);
                assert_eq!(received_files[0].name, "file1.txt");
                assert_eq!(received_files[0].path, None);
                assert_eq!(received_files[0].size, 1024);
                assert_eq!(received_files[1].name, "file2.pdf");
                assert_eq!(received_files[1].path, Some("docs".to_owned()));
                assert_eq!(received_files[1].size, 2048);
            }
            _ => panic!("Expected InitiateFileCopy message"),
        }
    }

    #[test]
    fn test_large_position_value_marshalling() {
        let (tx, mut rx) = create_test_input_channel();

        // Test with large position value (near u64 max)
        let large_position = u64::MAX - 1000;

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 1,
                index: 0,
                flags: FileContentsFlags::RANGE,
                position: large_position,
                size: 1024,
                clip_data_id: Some(1),
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                position,
                ..
            })) => {
                assert_eq!(position, large_position);
            }
            _ => panic!("Expected correct position marshalling"),
        }
    }

    #[test]
    fn test_zero_size_file() {
        let (tx, mut rx) = create_test_input_channel();

        let files = vec![FileMetadata {
            name: "empty.txt".to_owned(),
            path: None,
            size: 0,
            last_modified: 0,
            is_directory: false,
        }];

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::InitiateFileCopy { files },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::InitiateFileCopy {
                files: received_files,
            })) => {
                assert_eq!(received_files[0].size, 0);
            }
            _ => panic!("Expected zero-size file"),
        }
    }

    #[test]
    fn test_file_with_special_characters_in_name() {
        let (tx, mut rx) = create_test_input_channel();

        let files = vec![FileMetadata {
            name: "test file (1) [copy].txt".to_owned(),
            path: None,
            size: 100,
            last_modified: 0,
            is_directory: false,
        }];

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::InitiateFileCopy { files },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::InitiateFileCopy {
                files: received_files,
            })) => {
                assert_eq!(received_files[0].name, "test file (1) [copy].txt");
            }
            _ => panic!("Expected file with special characters"),
        }
    }

    #[test]
    fn test_empty_file_list() {
        let (tx, mut rx) = create_test_input_channel();

        let files: Vec<FileMetadata> = vec![];

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::InitiateFileCopy { files },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::InitiateFileCopy {
                files: received_files,
            })) => {
                assert!(received_files.is_empty());
            }
            _ => panic!("Expected empty file list"),
        }
    }

    #[test]
    fn test_flags_bits_conversion() {
        let (tx, mut rx) = create_test_input_channel();

        // Test SIZE flag (0x1)
        let size_flags = FileContentsFlags::SIZE;
        assert_eq!(size_flags.bits(), 0x1);

        // Test DATA flag (0x2)
        let data_flags = FileContentsFlags::RANGE;
        assert_eq!(data_flags.bits(), 0x2);

        // Test that flags convert correctly through the channel
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 1,
                index: 0,
                flags: FileContentsFlags::from_bits_truncate(0x1),
                position: 0,
                size: 8,
                clip_data_id: None,
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                flags, ..
            })) => {
                assert_eq!(flags.bits(), 0x1);
            }
            _ => panic!("Expected correct flags conversion"),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn display_updates_toggle_is_sent_only_while_the_server_supports_it() {
        // oracle: spec MS-RDPBCGR §2.2.7.1.1 - suppressOutputSupport tells whether the server supports the PDU.
        // oracle: spec MS-RDPBCGR §2.2.11.3.1 - desktopRect is present only when updates are allowed.
        assert_eq!(display_updates_toggle(true, false, (1024, 768)), Some(None));
        assert_eq!(display_updates_toggle(true, true, (1024, 768)), Some(Some((1024, 768))));
        assert_eq!(display_updates_toggle(false, false, (1024, 768)), None);
        assert_eq!(display_updates_toggle(false, true, (1024, 768)), None);
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn audio_playback_adpcm_extension_is_off_until_turned_on() {
        // oracle: mutant the extension not dispatched by its name, on by default, or not turned off.
        use iron_remote_desktop::SessionBuilder as _;

        let builder = SessionBuilder::create();
        assert!(!builder.0.borrow().audio_playback_adpcm);

        let builder = builder.extension(Extension::create("audio_playback_adpcm".to_owned(), JsValue::TRUE));
        assert!(builder.0.borrow().audio_playback_adpcm);

        let builder = builder.extension(Extension::create("audio_playback_adpcm".to_owned(), JsValue::FALSE));
        assert!(!builder.0.borrow().audio_playback_adpcm);
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn audio_input_extension_takes_a_callback() {
        // oracle: mutant the extension not dispatched by its name, or the microphone not turned off
        use iron_remote_desktop::SessionBuilder as _;

        let callback = js_sys::Function::new_no_args("");
        let builder = SessionBuilder::create().extension(Extension::create("audio_input".to_owned(), callback.into()));
        assert!(builder.0.borrow().audio_input_callback.is_some());

        let builder = builder.extension(Extension::create("audio_input".to_owned(), JsValue::NULL));
        assert!(builder.0.borrow().audio_input_callback.is_none());
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn enable_compression_extension_selects_mppc_64k() {
        // oracle: reference crates/ironrdp-client/src/config.rs - MPPC 64K is its type when compression is on.
        // oracle: mutant the extension not dispatched by its name, compression on by default, or not turned off.
        use iron_remote_desktop::SessionBuilder as _;

        let builder = SessionBuilder::create();
        assert_eq!(builder.0.borrow().compression_type, None);

        let builder = builder.extension(Extension::create("enable_compression".to_owned(), JsValue::TRUE));
        assert_eq!(builder.0.borrow().compression_type, Some(CompressionType::K64));

        let builder = builder.extension(Extension::create("enable_compression".to_owned(), JsValue::FALSE));
        assert_eq!(builder.0.borrow().compression_type, None);
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn the_camera_h264_extension_sets_the_flag() {
        // oracle: mutant the extension name `cameraH264` sends not matched
        use iron_remote_desktop::SessionBuilder as _;

        let builder = SessionBuilder::create().extension(Extension::create("camera_h264".to_owned(), JsValue::TRUE));

        assert!(builder.0.borrow().camera_h264);
    }
}

#[cfg(test)]
#[path = "audio_input_tests.rs"]
mod audio_input_tests;

#[cfg(test)]
#[path = "monitor_layout_tests.rs"]
mod monitor_layout_tests;

#[cfg(test)]
#[path = "remote_app_tests.rs"]
mod remote_app_tests;

#[cfg(test)]
#[path = "canvas_resized_tests.rs"]
mod canvas_resized_tests;

#[cfg(test)]
#[path = "stats_tests.rs"]
mod stats_tests;
