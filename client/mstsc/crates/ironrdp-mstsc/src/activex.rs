//! In-process activation and hosting of an ActiveX Remote Desktop client control.
//!
//! The control is either the IronRDP control that is linked into the executable or the one in the Windows `mstscax.dll`.
//! Both are created through their class factories, so no registration is involved.
//! Both are driven through the same `IMsRdpClient10` interfaces, and the few members that only one of them has are gated by [`Engine`].

use core::ffi::c_void;
use core::ptr;

use windows::Win32::Foundation::{E_FAIL, HWND, RECT};
use windows::Win32::System::Com::{IConnectionPoint, IConnectionPointContainer, IDispatch};
use windows::Win32::System::Ole::{
    IOleClientSite, IOleInPlaceActiveObject, IOleInPlaceObject, IOleObject, OLECLOSE_NOSAVE, OLEIVERB_INPLACEACTIVATE,
};
use windows::Win32::System::Variant::VARIANT;
use windows_core::{BSTR, ComObject, Error, GUID, HRESULT, IUnknown, Interface as _, Result};

use crate::automation::Automation;
use crate::credentials::Credentials;
use crate::engine::{Engine, Module};
use crate::events::{Event, EventSink, IMsTscAxEvents};
use crate::holder::Holder;
use crate::profile::{ConnectionType, GatewayUsage, Profile, split_server_address};
use crate::reasons;
use crate::resize::Layout;
use crate::site::Site;

/// `IMsTscNonScriptable`, which takes the password through its vtable only.
const IID_NON_SCRIPTABLE: GUID = GUID::from_u128(0xC1E6_743A_41C1_4A74_832A_0DD0_6C1C_7A0E);

/// `IMsRdpClientNonScriptable5`, which publishes `UseMultimon` through its vtable only.
const IID_NON_SCRIPTABLE5: GUID = GUID::from_u128(0x4F69_96D5_D7B1_412C_B0FF_0637_1856_6907);

/// `IMsRdpExtendedSettings`, which accepts named settings.
const IID_EXTENDED_SETTINGS: GUID = GUID::from_u128(0x302D_8188_0052_4807_806A_362B_628F_9AC5);

/// `IMsRdpClient9`, whose `UpdateSessionDisplaySettings` the IronRDP control's automation name lookup resolves to the two-argument `IRemoteDesktopClient` member instead.
const IID_CLIENT9: GUID = GUID::from_u128(0x2890_4001_04B6_436C_A55B_0AF1_A088_3DC9);

/// Vtable slot of `IMsRdpClient9::UpdateSessionDisplaySettings`: `IUnknown`, `IDispatch`, and `IMsTscAx` through `IMsRdpClient8` take 67 slots, then come `get_TransportSettings4` and `SyncSessionDisplaySettings`.
// UNTESTED: a wrong slot calls another member of both controls with seven integers, which can crash or silently do nothing.
// Only a live session checks it; after changing it, run the private-desktop resize fixture with both controls and see the server receive the layout.
const SLOT_UPDATE_SESSION_DISPLAY_SETTINGS: usize = 69;

/// Vtable slots: `IUnknown`, then `IMsTscNonScriptable` through `IMsRdpClientNonScriptable4` (10 + 2 + 2 + 20 + 16 methods).
const SLOT_PUT_USE_MULTIMON: usize = 53;
const SLOT_GET_USE_MULTIMON: usize = 54;
/// The first method after `IUnknown`: `put_Property` of `IMsRdpExtendedSettings` and `put_ClearTextPassword` of `IMsTscNonScriptable`.
const SLOT_FIRST_METHOD: usize = 3;

/// The control retries a dropped connection 20 times by default; `mstsc` retries 5 times.
const MAX_RECONNECT_ATTEMPTS: i32 = 5;

/// `NetworkConnectionType` for "detect automatically".
const NETWORK_TYPE_DETECT: u32 = 7;

/// How a session ended.
pub(crate) struct Ending {
    /// The user or this client asked for it, so nothing needs explaining.
    pub(crate) requested: bool,
    /// The control closed the session because the local user asked it to, without the shell being involved.
    pub(crate) local: bool,
    /// The remote computer was never reached, so no credentials were sent to it.
    pub(crate) unreached: bool,
    pub(crate) text: String,
}

/// One hosted control: its OLE site, event connection, and automation surface.
pub(crate) struct Control {
    engine: Engine,
    /// Which class of the library was created, for diagnostics.
    class: &'static str,
    automation: Automation,
    client: IDispatch,
    ole: IOleObject,
    in_place: IOleInPlaceObject,
    site: ComObject<Site>,
    client_site: IOleClientSite,
    connection: Option<(IConnectionPoint, u32)>,
    /// Declared after every field that holds an interface of the control, so the control's code outlives all of them.
    holder: Holder,
    /// Declared last: the window the holder destroys is served by the library, and so is every release above.
    #[expect(
        dead_code,
        reason = "held only so the library stays loaded until the control is gone"
    )]
    module: Option<Module>,
}

impl Control {
    /// Creates the control inside `parent` at `rect`, in the client coordinates of `parent`, and subscribes `on_event` to its events.
    ///
    /// `on_event` runs on the calling thread while the control is executing a call, so it must not call back into the control.
    pub(crate) fn new(engine: Engine, parent: HWND, rect: RECT, on_event: impl Fn(Event) + 'static) -> Result<Self> {
        // `module` comes first so it is released last, after the holder's window and every interface of the control.
        let crate::engine::Hosted { module, class, client } = engine.activate()?;
        let holder = Holder::new(parent, rect)?;
        let ole: IOleObject = client.cast()?;
        let in_place: IOleInPlaceObject = client.cast()?;
        let site = ComObject::new(Site::new(holder.hwnd(), local_rect(rect)));
        let client_site: IOleClientSite = site.to_interface();
        // SAFETY: the site is a live in-process object that outlives the control through `Control::drop`.
        unsafe { ole.SetClientSite(&client_site)? };

        let container: IConnectionPointContainer = client.cast()?;
        // SAFETY: `IMsTscAxEvents` is the event interface the control publishes.
        let point = unsafe { container.FindConnectionPoint(&IMsTscAxEvents::IID)? };
        let sink: IUnknown = ComObject::new(EventSink::new(on_event)).to_interface();
        // SAFETY: the sink answers the event interface and is kept alive by the connection until `Unadvise`.
        let cookie = unsafe { point.Advise(&sink)? };

        Ok(Self {
            engine,
            class,
            automation: Automation::new(client.clone()),
            client,
            ole,
            in_place,
            site,
            client_site,
            connection: Some((point, cookie)),
            holder,
            module,
        })
    }

    /// The control this client hosts and the version it reports, such as "Windows mstscax.dll 10.0.26100 (version 12)".
    pub(crate) fn describe(&self) -> String {
        let version = self
            .automation
            .get("Version")
            .ok()
            .and_then(|value| BSTR::try_from(&value).ok())
            .map(|text| text.to_string())
            .filter(|text| !text.is_empty());
        match version {
            Some(version) => format!("{} {version} ({})", self.engine.label(), self.class),
            None => format!("{} ({})", self.engine.label(), self.class),
        }
    }

    /// Applies the profile and the credentials, which the control accepts only while disconnected.
    ///
    /// Settings the connection cannot work without fail the call, and so does public mode, which must hold for the control's own records.
    /// Every other setting the control refuses is returned as a note, so the shell can say what was not applied.
    pub(crate) fn configure(
        &self,
        profile: &Profile,
        credentials: &Credentials,
        desktop_size: (i32, i32),
        scale: Option<(u32, u32)>,
        smart_sizing: bool,
        public: bool,
    ) -> Result<Vec<String>> {
        let control = &self.automation;
        // Both controls take the port apart from the host, as `mstsc` does.
        let (host, port) = split_server_address(&profile.address);
        control.put("Server", host.as_str())?;
        control.put("UserName", credentials.user_name.as_str())?;
        control.put("Domain", credentials.domain.as_str())?;
        // The published password member is not scriptable, and it is the only one the Windows control has.
        self.put_password(credentials.password())?;
        control.put("DesktopWidth", desktop_size.0)?;
        control.put("DesktopHeight", desktop_size.1)?;
        control.put("ColorDepth", profile.color_depth.control_bits())?;
        control.object("AdvancedSettings8")?.put(
            "AuthenticationLevel",
            u32::try_from(profile.server_authentication.level()).unwrap_or(2),
        )?;
        let advanced = control.object("AdvancedSettings")?;
        if let Some(port) = port {
            advanced.put("RDPPort", i32::from(port))?;
        }
        // The shell owns the full-screen transition: the control only asks for it.
        advanced.put("ContainerHandledFullScreen", 1i32)?;
        if public {
            // Both controls then neither read nor write user name hints, certificate exceptions, or saved credentials.
            advanced.put("PublicMode", true)?;
            let applied = advanced.get("PublicMode").and_then(|value| bool::try_from(&value))?;
            if !applied {
                return Err(Error::new(E_FAIL, "the control did not turn on public mode"));
            }
        }

        let mut notes = Vec::new();
        let mut note = |result: Result<()>| {
            if let Err(error) = result {
                notes.push(error.message());
            }
        };

        // The Windows control leaves Network Level Authentication off until its container turns it on, as `mstsc` does.
        note(advanced.put("EnableCredSspSupport", true));
        note(advanced.put("SmartSizing", smart_sizing));
        // The shell draws its own connection bar over the IronRDP control, whereas the Windows control brings its own.
        note(advanced.put(
            "DisplayConnectionBar",
            profile.show_connection_bar && !self.engine.shell_draws_connection_bar(),
        ));
        note(advanced.put("GrabFocusOnConnect", true));
        note(advanced.put("Compress", 1i32));
        note(advanced.put("BitmapPersistence", i32::from(profile.persistent_cache)));
        note(advanced.put("EnableAutoReconnect", profile.auto_reconnect));
        note(advanced.put("MaxReconnectAttempts", MAX_RECONNECT_ATTEMPTS));
        note(advanced.put("RedirectClipboard", profile.redirect_clipboard));
        note(advanced.put("RedirectPrinters", profile.redirect_printers));
        note(advanced.put("RedirectDrives", profile.redirect_drives));
        note(advanced.put("RedirectSmartCards", profile.redirect_smart_cards));
        note(advanced.put("RedirectPorts", profile.redirect_ports));
        note(advanced.put(
            "AudioRedirectionMode",
            u32::try_from(profile.audio_playback.value()).unwrap_or(2),
        ));
        note(advanced.put("AudioCaptureRedirectionMode", profile.audio_capture));
        note(advanced.put(
            "PerformanceFlags",
            i32::try_from(profile.experience.performance_flags()).unwrap_or_default(),
        ));
        note(advanced.put("NetworkConnectionType", network_type(profile.connection_type)));
        note(
            control
                .object("SecuredSettings")
                .and_then(|secured| secured.put("KeyboardHookMode", profile.keyboard.value())),
        );

        if profile.gateway_usage == GatewayUsage::Always {
            // UNTESTED: A refused gateway setting must stop the connection to avoid direct routing.
            // Exercise a control that rejects it.
            control.object("TransportSettings4").and_then(|gateway| {
                gateway.put("GatewayHostname", profile.gateway_host.trim())?;
                gateway.put("GatewayUsageMethod", 1u32)
            })?;
        }

        // The control shares the device location by default, which the dialog has no control for, so it is switched off here.
        note(self.put_extended("EnableLocationRedirection", VARIANT::from(false)));
        if self.engine.needs_failure_opt_in() {
            // The shell reports every disconnect itself, so the control must not show a second failure dialog.
            note(self.put_extended("IronRdpHostReportsFailures", VARIANT::from(true)));
        }
        if let Some((desktop_scale, device_scale)) = scale {
            // The session starts at the scale its later size changes keep.
            note(self.put_extended("DesktopScaleFactor", VARIANT::from(desktop_scale)));
            note(self.put_extended("DeviceScaleFactor", VARIANT::from(device_scale)));
        }
        note(self.put_multimon(profile.use_multimon));
        Ok(notes)
    }

    /// Creates the control's window under the holder and shows it in place.
    pub(crate) fn activate(&self) -> Result<()> {
        let rect = self.site.rect();
        // SAFETY: the site and holder window are valid, and `rect` outlives the call.
        unsafe {
            self.ole.DoVerb(
                OLEIVERB_INPLACEACTIVATE.0,
                ptr::null(),
                &self.client_site,
                0,
                self.holder.hwnd(),
                &rect,
            )
        }
    }

    /// Gives the keyboard focus to the control, as a container does when its frame window is activated.
    pub(crate) fn focus(&self) -> Result<()> {
        let active: IOleInPlaceActiveObject = self.client.cast()?;
        // SAFETY: `active` is the live in-place object of the hosted control.
        unsafe { active.OnFrameWindowActivate(true) }
    }

    /// Moves the control to `rect`, in the client coordinates of the application window.
    pub(crate) fn resize(&self, rect: RECT) -> Result<()> {
        self.holder.place(rect)?;
        let local = local_rect(rect);
        self.site.set_rect(local);
        // SAFETY: both rectangles are valid for the call.
        unsafe { self.in_place.SetObjectRects(&local, &local) }
    }

    pub(crate) fn connect(&self) -> Result<()> {
        self.automation.call("Connect", &mut []).map(drop)
    }

    pub(crate) fn disconnect(&self) -> Result<()> {
        self.automation.call("Disconnect", &mut []).map(drop)
    }

    /// Scales the remote desktop to the window (`true`) or shows it at its own size.
    pub(crate) fn set_smart_sizing(&self, enabled: bool) -> Result<()> {
        self.automation.object("AdvancedSettings")?.put("SmartSizing", enabled)
    }

    /// Asks the connected session for a desktop of `layout`, through `IMsRdpClient9::UpdateSessionDisplaySettings`, without reconnecting.
    ///
    /// The physical size and orientation are left unspecified, as `msrdc.exe` leaves them for a single monitor.
    pub(crate) fn update_display(&self, layout: Layout) -> Result<()> {
        let client = VtableInterface::new(&self.client, &IID_CLIENT9)?;
        client.call_u32s(
            SLOT_UPDATE_SESSION_DISPLAY_SETTINGS,
            [
                layout.width,
                layout.height,
                0, /* PhysicalWidth */
                0, /* PhysicalHeight */
                0, /* Orientation */
                layout.desktop_scale,
                layout.device_scale,
            ],
        )
    }

    /// Records that the session is full screen, which the control needs to show its connection bar.
    pub(crate) fn set_full_screen(&self, enabled: bool) -> Result<()> {
        self.automation.put("FullScreen", enabled)
    }

    /// Describes why the session ended, always including the numeric codes the control reported.
    ///
    /// The codes are the only detail that survives when the control cannot describe the disconnect.
    pub(crate) fn describe_disconnect(&self, reason: i32) -> Ending {
        let extended = self
            .automation
            .get("ExtendedDisconnectReason")
            .and_then(|value| i32::try_from(&value));
        let known = extended.as_ref().ok().copied();
        let codes = match &extended {
            Ok(extended) => format!("disconnect reason {reason}, extended reason {extended}"),
            Err(error) => format!(
                "disconnect reason {reason}, extended reason unavailable: {}",
                error.message()
            ),
        };
        let mut arguments = [
            VARIANT::from(reason.cast_unsigned()),
            VARIANT::from(known.unwrap_or_default().cast_unsigned()),
        ];
        let described = self
            .automation
            .call("GetErrorDescription", &mut arguments)
            .and_then(|value| BSTR::try_from(&value));

        let ours = reasons::explain(reason, known);
        let control = described
            .as_ref()
            .ok()
            .map(ToString::to_string)
            .filter(|text| !text.is_empty());
        let mut paragraphs = Vec::new();
        match (ours, control) {
            (Some(ours), Some(control)) => {
                paragraphs.push(ours.to_owned());
                paragraphs.push(control);
            }
            (Some(text), None) => paragraphs.push(text.to_owned()),
            (None, Some(text)) => paragraphs.push(text),
            (None, None) => paragraphs.push("The remote session ended and the control gave no reason.".to_owned()),
        }
        if let Err(error) = &described {
            paragraphs.push(format!(
                "The control could not describe the disconnect: {}",
                error.message()
            ));
        }
        paragraphs.push(format!("({codes})"));
        Ending {
            requested: reasons::is_requested(reason, known),
            local: reasons::is_local_close(reason, known),
            unreached: reasons::is_unreached(reason),
            text: paragraphs.join("\n\n"),
        }
    }

    /// Sets a setting that the control accepts by name only.
    fn put_extended(&self, name: &str, value: VARIANT) -> Result<()> {
        let settings = VtableInterface::new(&self.client, &IID_EXTENDED_SETTINGS)?;
        settings.put_property(SLOT_FIRST_METHOD, name, value)
    }

    /// Sets the password through `IMsTscNonScriptable::put_ClearTextPassword`.
    fn put_password(&self, password: &str) -> Result<()> {
        let credentials = VtableInterface::new(&self.client, &IID_NON_SCRIPTABLE)?;
        credentials.put_text(SLOT_FIRST_METHOD, password)
    }

    /// Turns multiple-monitor sessions on or off, then reads the value back to prove the right vtable entry was called.
    fn put_multimon(&self, enabled: bool) -> Result<()> {
        let monitors = VtableInterface::new(&self.client, &IID_NON_SCRIPTABLE5)?;
        // Automation booleans are -1 for true, and the control rejects any other nonzero value.
        let wanted = if enabled { -1 } else { 0 };
        monitors.put_short(SLOT_PUT_USE_MULTIMON, wanted)?;
        let stored = monitors.get_short(SLOT_GET_USE_MULTIMON)?;
        if stored == wanted {
            Ok(())
        } else {
            Err(Error::new(
                HRESULT(-2_147_467_259),
                format!("multiple-monitor setting reads back {stored} instead of {wanted}"),
            ))
        }
    }

    fn close(&mut self) {
        // Teardown is best effort: every step must still run, and a failing step leaves nothing to retry.
        if let Some((point, cookie)) = self.connection.take() {
            // SAFETY: the cookie came from `Advise` on this connection point.
            let _ = unsafe { point.Unadvise(cookie) };
        }
        // Closing deactivates in place and destroys the control's window.
        // SAFETY: the control is a live in-process object.
        let _ = unsafe { self.ole.Close(OLECLOSE_NOSAVE) };
        // SAFETY: the control is a live in-process object.
        let _ = unsafe { self.ole.SetClientSite(None) };
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.close();
    }
}

/// The `NetworkConnectionType` that matches a profile's connection speed.
fn network_type(kind: ConnectionType) -> u32 {
    if kind == ConnectionType::Detect {
        NETWORK_TYPE_DETECT
    } else {
        u32::try_from(kind.value()).unwrap_or(NETWORK_TYPE_DETECT)
    }
}

/// An interface of the control that is reached by vtable slot because automation does not publish its members.
struct VtableInterface(IUnknown);

impl VtableInterface {
    fn new(client: &IDispatch, iid: &GUID) -> Result<Self> {
        let mut raw = ptr::null_mut();
        // SAFETY: `raw` receives one interface reference on success.
        unsafe { client.query(iid, &mut raw) }.ok()?;
        // SAFETY: a successful query transferred ownership of one reference.
        Ok(Self(unsafe { IUnknown::from_raw(raw) }))
    }

    /// The address of vtable entry `slot`.
    fn entry(&self, slot: usize) -> *const *const c_void {
        // SAFETY: a COM object starts with a pointer to its vtable, which lists every method of the queried interface.
        let vtable = unsafe { self.0.as_raw().cast::<*const *const c_void>().read() };
        vtable.wrapping_add(slot)
    }

    fn put_short(&self, slot: usize, value: i16) -> Result<()> {
        type Method = unsafe extern "system" fn(*mut c_void, i16) -> HRESULT;
        // SAFETY: the slot holds the method with this signature, as the caller's slot constants state.
        let method = unsafe { self.entry(slot).cast::<Method>().read() };
        // SAFETY: the object and the argument are valid for the call.
        unsafe { method(self.0.as_raw(), value) }.ok()
    }

    fn get_short(&self, slot: usize) -> Result<i16> {
        type Method = unsafe extern "system" fn(*mut c_void, *mut i16) -> HRESULT;
        // SAFETY: the slot holds the method with this signature, as the caller's slot constants state.
        let method = unsafe { self.entry(slot).cast::<Method>().read() };
        let mut value = 0;
        // SAFETY: the object is valid and `value` receives the result.
        unsafe { method(self.0.as_raw(), &mut value) }.ok()?;
        Ok(value)
    }

    fn put_text(&self, slot: usize, text: &str) -> Result<()> {
        type Method = unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT;
        // SAFETY: the slot holds the method with this signature, as the caller's slot constants state.
        let method = unsafe { self.entry(slot).cast::<Method>().read() };
        let text = BSTR::from(text);
        // SAFETY: the object and the string are valid for the call.
        unsafe { method(self.0.as_raw(), text.as_ptr()) }.ok()
    }

    fn put_property(&self, slot: usize, name: &str, value: VARIANT) -> Result<()> {
        type Method = unsafe extern "system" fn(*mut c_void, *const u16, *mut VARIANT) -> HRESULT;
        // SAFETY: the slot holds the method with this signature, as the caller's slot constants state.
        let method = unsafe { self.entry(slot).cast::<Method>().read() };
        let name = BSTR::from(name);
        let mut value = value;
        // SAFETY: the object, the name and the variant are valid for the call.
        unsafe { method(self.0.as_raw(), name.as_ptr(), &mut value) }.ok()
    }

    fn call_u32s(&self, slot: usize, arguments: [u32; 7]) -> Result<()> {
        type Method = unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32, u32, u32) -> HRESULT;
        // SAFETY: the slot holds the method with this signature, as the caller's slot constants state.
        let method = unsafe { self.entry(slot).cast::<Method>().read() };
        let [a, b, c, d, e, f, g] = arguments;
        // SAFETY: the object is valid and the arguments are plain integers.
        unsafe { method(self.0.as_raw(), a, b, c, d, e, f, g) }.ok()
    }
}

/// The same rectangle moved to the origin, which is how the holder window sees it.
fn local_rect(rect: RECT) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: rect.right - rect.left,
        bottom: rect.bottom - rect.top,
    }
}
