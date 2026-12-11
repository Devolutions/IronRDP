//! Supplies the remote client's camera, microphone and authenticator to the patched CEF runtime.
//!
//! The runtime always starts with these devices enabled, so pages never reach host cameras,
//! microphones or authenticators: without client input, the camera has no frames,
//! the microphone is silent, and Web Authentication requests fail.

use std::ffi::{CStr, CString, c_char, c_float, c_int, c_void};
use std::time::Duration;

use crate::patched_runtime::Library;

/// Switches that replace capture devices with the embedder-fed camera and microphone.
///
/// The camera copies frames into shared memory; macOS otherwise expects zero-copy NV12 IOSurfaces.
pub const MEDIA_SWITCHES: [&str; 3] = [
    "use-fake-device-for-media-stream",
    "remote-media-capture",
    "disable-video-capture-use-gpu-memory-buffer",
];
/// Switch that sends every Web Authentication request to the embedder.
pub const WEBAUTHN_SWITCH: &str = "remote-webauthn";
/// Switch that sends permission prompts to the embedder even on a headless screen,
/// such as the headless Ozone platform on Linux.
pub const PERMISSION_PROMPTS_SWITCH: &str = "remote-permission-prompts";
/// The embedder feeds devices from the browser process, so capture must run there.
pub const ENABLE_FEATURES: &str = "RunVideoCaptureServiceInBrowserProcess";
/// Echo cancellation stays in the renderer: the in-process audio service would join its processing thread on the UI thread.
pub const DISABLE_FEATURES: &str = "AudioServiceOutOfProcess,ChromeWideEchoCancellation";

const INVALID: c_int = -1;
const UNKNOWN: c_int = -3;

/// Pixel layouts accepted by [`RemoteMedia::push_camera_frame`], with tightly packed planes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
#[cfg_attr(
    not(feature = "device-simulator"),
    expect(dead_code, reason = "the CEF API also accepts BGRA camera frames")
)]
pub enum PixelFormat {
    I420 = 0,
    Nv12 = 1,
    Yuy2 = 2,
    /// 32 bits per pixel, blue in the lowest address.
    Bgra = 3,
    Mjpeg = 4,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraFormat {
    pub width: u32,
    pub height: u32,
    pub frame_rate: f32,
}

#[repr(C)]
struct RawAuthenticatorRequest {
    rp_id: *const c_char,
    origin: *const c_char,
    client_data_json: *const u8,
    client_data_json_size: usize,
    ctap_request: *const u8,
    ctap_request_size: usize,
    timeout_ms: u32,
    attachment: u32,
    user_verification: u32,
    attestation: u32,
    require_resident_key: c_int,
    prefer_resident_key: c_int,
}

#[repr(C)]
pub(crate) struct RawPasskey {
    pub(crate) credential_id: *const u8,
    pub(crate) credential_id_size: usize,
    pub(crate) user_id: *const u8,
    pub(crate) user_id_size: usize,
    pub(crate) user_name: *const c_char,
    pub(crate) user_display_name: *const c_char,
    pub(crate) authenticator_name: *const c_char,
}

type Enabled = unsafe extern "C" fn() -> c_int;
type GetFormat = unsafe extern "C" fn(*mut c_int, *mut c_int, *mut c_float) -> c_int;
type PushFrame = unsafe extern "C" fn(c_int, c_int, c_int, *const u8, usize, i64) -> c_int;
type PushAudio = unsafe extern "C" fn(*const i16, usize, c_int, c_int) -> c_int;
type ResetAudio = unsafe extern "C" fn();
type RequestFn = unsafe extern "C" fn(*mut c_void, u64, *const RawAuthenticatorRequest);
type CancelFn = unsafe extern "C" fn(*mut c_void, u64);
type SetHandler = unsafe extern "C" fn(Option<RequestFn>, Option<CancelFn>, *mut c_void) -> c_int;
type Respond = unsafe extern "C" fn(u64, *const u8, usize) -> c_int;
type SetPlatform = unsafe extern "C" fn(c_int) -> c_int;
type QueryFn = unsafe extern "C" fn(*mut c_void, u64, *const c_char);
type OfferFn = unsafe extern "C" fn(*mut c_void, u64, c_int, *const c_char, *const RawPasskey, usize);
type SetAutofill = unsafe extern "C" fn(Option<QueryFn>, Option<OfferFn>, *mut c_void) -> c_int;
type RespondPasskeys = unsafe extern "C" fn(u64, *const RawPasskey, usize) -> c_int;
type SelectPasskey = unsafe extern "C" fn(u64, *const u8, usize) -> c_int;

/// The remote camera and microphone. Every method is callable from any thread.
#[derive(Clone, Copy)]
pub struct RemoteMedia {
    get_format: GetFormat,
    push_frame: PushFrame,
    microphone_active: Enabled,
    push_audio: PushAudio,
    reset_audio: ResetAudio,
}

impl RemoteMedia {
    pub fn load() -> anyhow::Result<Self> {
        let library = Library::open()?;
        // SAFETY: Each name is resolved to the signature the patched runtime declares for it.
        let (enabled, get_format, push_frame, microphone_active, push_audio, reset_audio) = unsafe {
            (
                library.symbol::<Enabled>(c"cef_remote_media_enabled")?,
                library.symbol::<GetFormat>(c"cef_remote_camera_get_format")?,
                library.symbol::<PushFrame>(c"cef_remote_camera_push_frame")?,
                library.symbol::<Enabled>(c"cef_remote_microphone_active")?,
                library.symbol::<PushAudio>(c"cef_remote_microphone_push")?,
                library.symbol::<ResetAudio>(c"cef_remote_microphone_reset")?,
            )
        };
        // SAFETY: The function takes no arguments and only reads the command line.
        anyhow::ensure!(
            unsafe { enabled() } == 1,
            "the CEF runtime did not enable its remote camera and microphone"
        );
        Ok(Self {
            get_format,
            push_frame,
            microphone_active,
            push_audio,
            reset_audio,
        })
    }

    /// Returns the format a page requested, or `None` while no page captures the camera.
    pub fn camera_format(&self) -> Option<CameraFormat> {
        let (mut width, mut height, mut frame_rate) = (0, 0, 0.0);
        // SAFETY: The outputs are writable locals.
        let capturing = unsafe { (self.get_format)(&mut width, &mut height, &mut frame_rate) } == 1;
        capturing.then_some(CameraFormat {
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
            frame_rate,
        })
    }

    /// Delivers one frame; returns `false` when no page is capturing.
    pub fn push_camera_frame(
        &self,
        format: PixelFormat,
        width: u32,
        height: u32,
        data: &[u8],
        timestamp: Duration,
    ) -> anyhow::Result<bool> {
        let timestamp = i64::try_from(timestamp.as_micros())?;
        // SAFETY: `data` is readable for its length.
        let status = unsafe {
            (self.push_frame)(
                format as c_int,
                c_int::try_from(width)?,
                c_int::try_from(height)?,
                data.as_ptr(),
                data.len(),
                timestamp,
            )
        };
        match status {
            0 => Ok(true),
            1 => Ok(false),
            _ => anyhow::bail!(
                "remote camera rejected a {width}x{height} {format:?} frame of {} bytes",
                data.len()
            ),
        }
    }

    /// Returns the number of open microphone streams.
    pub fn microphone_streams(&self) -> u32 {
        // SAFETY: The function takes no arguments.
        u32::try_from(unsafe { (self.microphone_active)() }).unwrap_or(0)
    }

    /// Appends interleaved samples; audio older than one second is dropped.
    pub fn push_microphone(&self, samples: &[i16], channels: u16, sample_rate: u32) -> anyhow::Result<()> {
        let channel_count = usize::from(channels);
        anyhow::ensure!(
            channel_count != 0 && samples.len().is_multiple_of(channel_count),
            "microphone samples do not fill whole frames"
        );
        // SAFETY: `samples` holds `samples.len() / channels` whole frames.
        let status = unsafe {
            (self.push_audio)(
                samples.as_ptr(),
                samples.len() / channel_count,
                c_int::from(channels),
                c_int::try_from(sample_rate)?,
            )
        };
        anyhow::ensure!(
            status == 0,
            "remote microphone rejected {channels} channels at {sample_rate} Hz"
        );
        Ok(())
    }

    pub fn reset_microphone(&self) {
        // SAFETY: The patched CEF function takes no arguments and resets its shared audio buffer.
        unsafe { (self.reset_audio)() };
    }
}

/// Parameters of one browser Web Authentication ceremony.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatorRequest {
    pub rp_id: String,
    pub origin: String,
    pub client_data_json: Vec<u8>,
    /// CTAP2 command byte (`0x01` or `0x02`) followed by its CBOR parameter map.
    pub ctap_request: Vec<u8>,
    pub timeout_ms: u32,
    pub attachment: u32,
    pub user_verification: u32,
    pub attestation: u32,
    pub require_resident_key: bool,
    pub prefer_resident_key: bool,
}

/// A passkey that the remote client's platform authenticator holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Passkey {
    pub credential_id: Vec<u8>,
    pub user_id: Vec<u8>,
    pub user_name: String,
    pub user_display_name: String,
    /// Where the passkey is stored, such as "Windows Hello"; may be empty.
    pub authenticator_name: String,
}

/// A message from the browser to the remote authenticator.
#[derive(Debug, PartialEq, Eq)]
pub enum AuthenticatorEvent {
    Request {
        id: u64,
        request: AuthenticatorRequest,
    },
    Cancel {
        id: u64,
    },
    /// A page waits for passkey autofill: list the client's passkeys for `rp_id` with
    /// [`AuthenticatorResponder::respond_passkeys`].
    PasskeyQuery {
        id: u64,
        rp_id: String,
    },
    /// Passkeys to offer for a page's pending autofill sign-in in the browser `browser_id`, the CEF browser
    /// identifier, until the same `id` comes again with none. The one the user picks goes to
    /// [`AuthenticatorResponder::select_passkey`].
    PasskeyOffer {
        id: u64,
        browser_id: i32,
        rp_id: String,
        passkeys: Vec<Passkey>,
    },
}

type Handler = Box<dyn Fn(AuthenticatorEvent)>;

/// Answers authenticator requests and updates platform availability from any thread.
#[derive(Clone, Copy)]
pub struct AuthenticatorResponder {
    respond: Respond,
    set_platform: SetPlatform,
    /// Passkey autofill, which older runtimes lack.
    autofill: Option<AutofillResponder>,
}

#[derive(Clone, Copy)]
struct AutofillResponder {
    respond: RespondPasskeys,
    select: SelectPasskey,
}

impl AuthenticatorResponder {
    /// Completes request `id` with a CTAP2 response: status byte, then CBOR.
    /// An empty response fails the request.
    pub fn respond(&self, id: u64, response: &[u8]) -> anyhow::Result<()> {
        // SAFETY: `response` is readable for its length.
        let status = unsafe { (self.respond)(id, response.as_ptr(), response.len()) };
        match status {
            0 | UNKNOWN => Ok(()),
            INVALID => anyhow::bail!("remote authenticator response was invalid"),
            _ => anyhow::bail!("remote authenticator response failed with {status}"),
        }
    }

    /// Sets whether pages see a user-verifying platform authenticator.
    pub fn set_platform_available(&self, available: bool) -> anyhow::Result<()> {
        // SAFETY: The function takes a plain integer and schedules UI-thread state update.
        let status = unsafe { (self.set_platform)(c_int::from(available)) };
        anyhow::ensure!(status == 0, "remote platform authenticator update failed with {status}");
        Ok(())
    }

    /// Answers [`AuthenticatorEvent::PasskeyQuery`] `id` with the client's passkeys, none when it cannot list them.
    pub fn respond_passkeys(&self, id: u64, passkeys: &[Passkey]) -> anyhow::Result<()> {
        let Some(autofill) = self.autofill else {
            // Without autofill in the runtime, no query was asked.
            return Ok(());
        };
        let text = |value: &str| CString::new(value.replace('\0', "")).unwrap_or_default();
        let strings: Vec<[CString; 3]> = passkeys
            .iter()
            .map(|passkey| {
                [
                    text(&passkey.user_name),
                    text(&passkey.user_display_name),
                    text(&passkey.authenticator_name),
                ]
            })
            .collect();
        let raw: Vec<RawPasskey> = passkeys
            .iter()
            .zip(&strings)
            .map(|(passkey, [name, display_name, authenticator])| RawPasskey {
                credential_id: passkey.credential_id.as_ptr(),
                credential_id_size: passkey.credential_id.len(),
                user_id: passkey.user_id.as_ptr(),
                user_id_size: passkey.user_id.len(),
                user_name: name.as_ptr(),
                user_display_name: display_name.as_ptr(),
                authenticator_name: authenticator.as_ptr(),
            })
            .collect();
        // SAFETY: Every pointer in `raw` borrows from `passkeys` or `strings`, which outlive the call.
        let status = unsafe { (autofill.respond)(id, raw.as_ptr(), raw.len()) };
        match status {
            0 | UNKNOWN => Ok(()),
            _ => anyhow::bail!("remote passkey list failed with {status}"),
        }
    }

    /// Signs in with `credential_id` from [`AuthenticatorEvent::PasskeyOffer`] `offer`, which ends the offer.
    /// The sign-in then arrives as an [`AuthenticatorEvent::Request`].
    pub fn select_passkey(&self, offer: u64, credential_id: &[u8]) -> anyhow::Result<()> {
        let autofill = self
            .autofill
            .ok_or_else(|| anyhow::anyhow!("the CEF runtime has no passkey autofill"))?;
        // SAFETY: `credential_id` is readable for its length.
        let status = unsafe { (autofill.select)(offer, credential_id.as_ptr(), credential_id.len()) };
        match status {
            0 => Ok(()),
            UNKNOWN => anyhow::bail!("the passkey offer ended"),
            _ => anyhow::bail!("remote passkey selection failed with {status}"),
        }
    }
}

/// The remote Web Authentication authenticator. Create and drop it on the CEF UI thread.
pub struct RemoteAuthenticator {
    set_handler: SetHandler,
    set_autofill: Option<SetAutofill>,
    responder: AuthenticatorResponder,
    handler: Option<Box<Handler>>,
    _not_send: std::marker::PhantomData<*mut ()>,
}

impl RemoteAuthenticator {
    pub fn load() -> anyhow::Result<Self> {
        let library = Library::open()?;
        // SAFETY: Each name is resolved to the signature the patched runtime declares for it.
        let (enabled, set_handler, respond, set_platform) = unsafe {
            (
                library.symbol::<Enabled>(c"cef_remote_webauthn_enabled")?,
                library.symbol::<SetHandler>(c"cef_remote_webauthn_set_handler")?,
                library.symbol::<Respond>(c"cef_remote_webauthn_respond")?,
                library.symbol::<SetPlatform>(c"cef_remote_webauthn_set_platform_available")?,
            )
        };
        // SAFETY: The function takes no arguments and only reads the command line.
        anyhow::ensure!(
            unsafe { enabled() } == 1,
            "the CEF runtime did not enable its remote authenticator"
        );
        // SAFETY: Each name is resolved to the signature the patched runtime declares for it.
        let autofill = unsafe {
            (
                library.symbol::<SetAutofill>(c"cef_remote_webauthn_set_autofill_handler"),
                library.symbol::<RespondPasskeys>(c"cef_remote_webauthn_respond_credentials"),
                library.symbol::<SelectPasskey>(c"cef_remote_webauthn_select_credential"),
            )
        };
        let (set_autofill, autofill) = match autofill {
            (Ok(set), Ok(respond), Ok(select)) => (Some(set), Some(AutofillResponder { respond, select })),
            _ => {
                tracing::info!("The CEF runtime has no passkey autofill; pages see it as unavailable");
                (None, None)
            }
        };
        Ok(Self {
            set_handler,
            set_autofill,
            responder: AuthenticatorResponder {
                respond,
                set_platform,
                autofill,
            },
            handler: None,
            _not_send: std::marker::PhantomData,
        })
    }

    pub fn responder(&self) -> AuthenticatorResponder {
        self.responder
    }

    /// Delivers requests, cancellations and, when the runtime has them, passkey queries and offers to `handler` on
    /// the CEF UI thread.
    pub fn set_handler(&mut self, handler: impl Fn(AuthenticatorEvent) + 'static) -> anyhow::Result<()> {
        let handler: Box<Handler> = Box::new(Box::new(handler));
        let context = std::ptr::from_ref::<Handler>(&handler).cast_mut().cast::<c_void>();
        // SAFETY: On the UI thread the runtime installs the callbacks before returning, and `context`
        // stays valid until the callbacks are replaced in `clear` or a later `set_handler`.
        let status = unsafe { (self.set_handler)(Some(on_request), Some(on_cancel), context) };
        anyhow::ensure!(status == 0, "remote authenticator handler failed with {status}");
        if let Some(set_autofill) = self.set_autofill {
            // SAFETY: As above, for the autofill callbacks.
            let status = unsafe { set_autofill(Some(on_passkey_query), Some(on_passkey_offer), context) };
            if status != 0 {
                // SAFETY: Null callbacks remove the handler installed above before `handler` is dropped.
                unsafe { (self.set_handler)(None, None, std::ptr::null_mut()) };
                anyhow::bail!("remote passkey autofill handler failed with {status}");
            }
        }
        self.handler = Some(handler);
        Ok(())
    }

    /// Removes the handler, failing pending requests and answering pending passkey queries with none.
    pub fn clear(&mut self) {
        if let Some(set_autofill) = self.set_autofill {
            // SAFETY: Null callbacks remove the autofill handler before the previous context is dropped.
            unsafe { set_autofill(None, None, std::ptr::null_mut()) };
        }
        // SAFETY: Null callbacks remove the handler before the previous context is dropped.
        unsafe { (self.set_handler)(None, None, std::ptr::null_mut()) };
        self.handler = None;
    }

    /// Sets whether pages see a user-verifying platform authenticator.
    pub fn set_platform_available(&self, available: bool) -> anyhow::Result<()> {
        self.responder.set_platform_available(available)
    }
}

impl Drop for RemoteAuthenticator {
    fn drop(&mut self) {
        if self.handler.is_some() {
            self.clear();
        }
    }
}

unsafe fn copy_bytes(ptr: *const u8, len: usize) -> Vec<u8> {
    if ptr.is_null() || len == 0 {
        Vec::new()
    } else {
        // SAFETY: Caller guarantees `ptr` points to `len` readable bytes for this call.
        unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
    }
}

unsafe fn copy_cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated string for this call.
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
    }
}

unsafe extern "C" fn on_request(context: *mut c_void, id: u64, raw: *const RawAuthenticatorRequest) {
    // SAFETY: `context` is the live handler installed by `set_handler`.
    let handler = unsafe { &*context.cast::<Handler>() };
    if raw.is_null() {
        return;
    }
    // SAFETY: The runtime passes a valid struct pointer whose fields stay valid during this call.
    let raw = unsafe { &*raw };
    let request = unsafe {
        AuthenticatorRequest {
            rp_id: copy_cstr(raw.rp_id),
            origin: copy_cstr(raw.origin),
            client_data_json: copy_bytes(raw.client_data_json, raw.client_data_json_size),
            ctap_request: copy_bytes(raw.ctap_request, raw.ctap_request_size),
            timeout_ms: raw.timeout_ms,
            attachment: raw.attachment,
            user_verification: raw.user_verification,
            attestation: raw.attestation,
            require_resident_key: raw.require_resident_key != 0,
            prefer_resident_key: raw.prefer_resident_key != 0,
        }
    };
    handler(AuthenticatorEvent::Request { id, request });
}

unsafe extern "C" fn on_cancel(context: *mut c_void, id: u64) {
    // SAFETY: `context` is the live handler installed by `set_handler`.
    let handler = unsafe { &*context.cast::<Handler>() };
    handler(AuthenticatorEvent::Cancel { id });
}

unsafe extern "C" fn on_passkey_query(context: *mut c_void, id: u64, rp_id: *const c_char) {
    // SAFETY: `context` is the live handler installed by `set_handler`.
    let handler = unsafe { &*context.cast::<Handler>() };
    // SAFETY: The runtime passes a NUL-terminated string valid during this call.
    let rp_id = unsafe { copy_cstr(rp_id) };
    handler(AuthenticatorEvent::PasskeyQuery { id, rp_id });
}

unsafe extern "C" fn on_passkey_offer(
    context: *mut c_void,
    id: u64,
    browser_id: c_int,
    rp_id: *const c_char,
    passkeys: *const RawPasskey,
    count: usize,
) {
    // SAFETY: `context` is the live handler installed by `set_handler`.
    let handler = unsafe { &*context.cast::<Handler>() };
    let raw = if passkeys.is_null() || count == 0 {
        &[][..]
    } else {
        // SAFETY: The runtime passes `count` structs whose fields stay valid during this call.
        unsafe { std::slice::from_raw_parts(passkeys, count) }
    };
    let passkeys = raw
        .iter()
        // SAFETY: As above, for each field.
        .map(|raw| unsafe {
            Passkey {
                credential_id: copy_bytes(raw.credential_id, raw.credential_id_size),
                user_id: copy_bytes(raw.user_id, raw.user_id_size),
                user_name: copy_cstr(raw.user_name),
                user_display_name: copy_cstr(raw.user_display_name),
                authenticator_name: copy_cstr(raw.authenticator_name),
            }
        })
        .collect();
    // SAFETY: The runtime passes a NUL-terminated string valid during this call.
    let rp_id = unsafe { copy_cstr(rp_id) };
    handler(AuthenticatorEvent::PasskeyOffer {
        id,
        browser_id,
        rp_id,
        passkeys,
    });
}

#[cfg(test)]
unsafe extern "C" fn no_op_reset_audio() {}

#[cfg(test)]
impl RemoteMedia {
    pub(crate) fn for_test(
        get_format: GetFormat,
        push_frame: PushFrame,
        microphone_active: Enabled,
        push_audio: PushAudio,
    ) -> Self {
        Self {
            get_format,
            push_frame,
            microphone_active,
            push_audio,
            reset_audio: no_op_reset_audio,
        }
    }

    pub(crate) fn for_test_with_reset(
        get_format: GetFormat,
        push_frame: PushFrame,
        microphone_active: Enabled,
        push_audio: PushAudio,
        reset_audio: ResetAudio,
    ) -> Self {
        Self {
            get_format,
            push_frame,
            microphone_active,
            push_audio,
            reset_audio,
        }
    }
}

#[cfg(test)]
impl AuthenticatorResponder {
    pub(crate) fn for_test(respond: Respond, set_platform: SetPlatform) -> Self {
        Self {
            respond,
            set_platform,
            autofill: None,
        }
    }

    pub(crate) fn for_test_with_autofill(
        respond: Respond,
        set_platform: SetPlatform,
        respond_passkeys: RespondPasskeys,
        select: SelectPasskey,
    ) -> Self {
        Self {
            respond,
            set_platform,
            autofill: Some(AutofillResponder {
                respond: respond_passkeys,
                select,
            }),
        }
    }
}
