//! In-process activation and hosting of the IronRDP ActiveX control.
//!
//! The control crate is linked into the executable, so its class factory is called directly and no registration is involved.

use core::ptr;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{IClassFactory, IConnectionPoint, IConnectionPointContainer, IDispatch};
use windows::Win32::System::Ole::{
    IOleClientSite, IOleInPlaceObject, IOleObject, OLECLOSE_NOSAVE, OLEIVERB_INPLACEACTIVATE,
};
use windows::Win32::System::Variant::VARIANT;
use windows_core::{BSTR, ComObject, GUID, IUnknown, Interface as _, Result};

use crate::automation::Automation;
use crate::events::{Event, EventSink, IMsTscAxEvents};
use crate::holder::Holder;
use crate::site::Site;

/// `IronRDP.ActiveX` class identifier.
const CLSID_IRONRDP_ACTIVEX: GUID = GUID::from_u128(0x5D3E_2B4C_6860_462E_8E9D_0C4D_2B09_4C5F);

/// `IMsRdpClient10`, the newest published client interface.
const IID_IMSRDPCLIENT10: GUID = GUID::from_u128(0x7ED9_2C39_EB38_4927_A70A_708A_C5A5_9321);

/// `AuthenticationLevel` value that warns about certificates the control cannot validate, which is the `mstsc` default.
const AUTHENTICATION_LEVEL_WARN: u32 = 2;

/// Connection parameters supplied by the user.
pub(crate) struct Settings {
    pub(crate) server: String,
    pub(crate) user_name: String,
    pub(crate) domain: String,
    pub(crate) password: String,
    pub(crate) desktop_width: i32,
    pub(crate) desktop_height: i32,
    pub(crate) play_audio: bool,
}

/// One hosted control: its OLE site, event connection, and automation surface.
pub(crate) struct Control {
    automation: Automation,
    ole: IOleObject,
    in_place: IOleInPlaceObject,
    site: ComObject<Site>,
    client_site: IOleClientSite,
    connection: Option<(IConnectionPoint, u32)>,
    /// Declared last so the control's window is gone before the window that parents it.
    holder: Holder,
}

impl Control {
    /// Creates the control inside `parent` at `rect`, in the client coordinates of `parent`, and subscribes `on_event` to its events.
    ///
    /// `on_event` runs on the calling thread while the control is executing a call, so it must not call back into the control.
    pub(crate) fn new(parent: HWND, rect: RECT, on_event: impl Fn(Event) + 'static) -> Result<Self> {
        let holder = Holder::new(parent, rect)?;
        let client = create_client()?;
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
            automation: Automation::new(client),
            ole,
            in_place,
            site,
            client_site,
            connection: Some((point, cookie)),
            holder,
        })
    }

    /// Applies the connection settings, which the control accepts only while disconnected.
    pub(crate) fn configure(&self, settings: &Settings) -> Result<()> {
        let control = &self.automation;
        control.put("Server", settings.server.as_str())?;
        control.put("UserName", settings.user_name.as_str())?;
        control.put("Domain", settings.domain.as_str())?;
        control.put("IronRdpPassword", settings.password.as_str())?;
        control.put("DesktopWidth", settings.desktop_width)?;
        control.put("DesktopHeight", settings.desktop_height)?;
        control.put("ColorDepth", 32i32)?;

        let advanced = control.object("AdvancedSettings")?;
        advanced.put("SmartSizing", true)?;
        advanced.put("DisplayConnectionBar", false)?;
        advanced.put("GrabFocusOnConnect", true)?;
        // The control's defaults differ from `mstsc`, so every redirection is chosen here: only the clipboard is shared.
        advanced.put("RedirectClipboard", true)?;
        advanced.put("RedirectDrives", false)?;
        advanced.put("RedirectPrinters", false)?;
        advanced.put("RedirectPorts", false)?;
        advanced.put("RedirectSmartCards", false)?;
        // Mode 0 plays remote audio here, as `mstsc` does by default; mode 2 requests no audio channel at all.
        advanced.put("AudioRedirectionMode", if settings.play_audio { 0u32 } else { 2u32 })?;
        control
            .object("AdvancedSettings8")?
            .put("AuthenticationLevel", AUTHENTICATION_LEVEL_WARN)?;
        Ok(())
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

    /// Describes why the session ended, always including the numeric codes the control reported.
    ///
    /// The codes are the only detail that survives when the control cannot describe the disconnect.
    pub(crate) fn describe_disconnect(&self, reason: i32) -> String {
        let extended = self
            .automation
            .get("ExtendedDisconnectReason")
            .and_then(|value| i32::try_from(&value));
        let codes = match &extended {
            Ok(extended) => format!("disconnect reason {reason}, extended reason {extended}"),
            Err(error) => format!(
                "disconnect reason {reason}, extended reason unavailable: {}",
                error.message()
            ),
        };
        let mut arguments = [
            VARIANT::from(reason.cast_unsigned()),
            VARIANT::from(extended.unwrap_or_default().cast_unsigned()),
        ];
        let description = self
            .automation
            .call("GetErrorDescription", &mut arguments)
            .and_then(|value| BSTR::try_from(&value));
        match description {
            Ok(text) if !text.is_empty() => format!("{text} ({codes})"),
            Ok(_) => format!("The remote session ended ({codes})."),
            Err(error) => format!(
                "The remote session ended and the control could not describe why: {} ({codes})",
                error.message()
            ),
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

/// The same rectangle moved to the origin, which is how the holder window sees it.
fn local_rect(rect: RECT) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: rect.right - rect.left,
        bottom: rect.bottom - rect.top,
    }
}

/// Creates the control and returns it as an `IMsRdpClient10` dispatch interface.
pub(crate) fn create_client() -> Result<IDispatch> {
    let mut raw = ptr::null_mut();
    // SAFETY: both identifiers outlive the call and `raw` receives one factory reference.
    unsafe { ironrdpax::DllGetClassObject(&CLSID_IRONRDP_ACTIVEX, &IClassFactory::IID, &mut raw) }.ok()?;
    // SAFETY: a successful call transferred ownership of one `IClassFactory` reference.
    let factory = unsafe { IClassFactory::from_raw(raw) };
    // SAFETY: the factory is a live in-process object and there is no outer unknown.
    let client: IDispatch = unsafe { factory.CreateInstance(None)? };
    // The control must answer for the interface it is driven through.
    let mut client10 = ptr::null_mut();
    // SAFETY: `client10` receives one interface reference on success.
    unsafe { client.query(&IID_IMSRDPCLIENT10, &mut client10) }.ok()?;
    // SAFETY: a successful query transferred ownership of one reference.
    drop(unsafe { IUnknown::from_raw(client10) });
    Ok(client)
}
