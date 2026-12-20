//! The two ActiveX controls the client can host, and how each is brought into the process.
//!
//! The IronRDP control is linked into the executable, so its class factory is called directly.
//! The Windows control lives in `mstscax.dll` in the system folder.
//! It is loaded by name from that folder alone and its class factory is called directly as well, so neither control needs registration and the executable needs no import for either.

use core::ffi::c_void;
use core::fmt;
use core::ptr;

use windows::Win32::Foundation::{FreeLibrary, HMODULE, S_OK};
use windows::Win32::System::Com::{IClassFactory, IDispatch};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows_core::{Error, GUID, HRESULT, IUnknown, Interface as _, Result, s, w};

/// `IronRDP.ActiveX` class identifier.
const CLSID_IRONRDP_ACTIVEX: GUID = GUID::from_u128(0x5D3E_2B4C_6860_462E_8E9D_0C4D_2B09_4C5F);

/// `IMsRdpClient10`, the newest published client interface, which both controls must answer.
const IID_IMSRDPCLIENT10: GUID = GUID::from_u128(0x7ED9_2C39_EB38_4927_A70A_708A_C5A5_9321);

/// The client control classes of `mstscax.dll`, newest first, because the newest class a given Windows build offers is the one `mstsc.exe` uses.
const MICROSOFT_CLASSES: [(GUID, &str); 6] = [
    (GUID::from_u128(0x3F85_9AA3_C2D4_4FAA_B0E4_FD0C_9C4E_5E3A), "version 13"),
    (GUID::from_u128(0x1DF7_C823_B2D4_4B54_975A_F2AC_5D7C_F8B8), "version 12"),
    (GUID::from_u128(0xA0C6_3C30_F08D_4AB4_907C_3490_5D77_0C7D), "version 11"),
    (GUID::from_u128(0x8B91_8B82_7985_4C24_89DF_C33A_D2BB_FBCD), "version 10"),
    (GUID::from_u128(0xA3BC_03A0_041D_42E3_AD22_882B_7865_C9C5), "version 9"),
    (GUID::from_u128(0x54D3_8BF7_B1EF_4479_9674_1BD6_EA46_5258), "version 8"),
];

type GetClassObject = unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnloadNow = unsafe extern "system" fn() -> HRESULT;

/// Which control draws the remote session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Engine {
    /// The IronRDP control linked into the executable.
    #[default]
    IronRdp,
    /// The Remote Desktop client control that Windows ships in `mstscax.dll`.
    Microsoft,
}

impl Engine {
    pub(crate) const ALL: [Self; 2] = [Self::IronRdp, Self::Microsoft];

    /// The name used on the command line and in the saved preferences.
    pub(crate) const fn switch_value(self) -> &'static str {
        match self {
            Self::IronRdp => "ironrdp",
            Self::Microsoft => "mstscax",
        }
    }

    /// The name shown to the user.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::IronRdp => "IronRDP control",
            Self::Microsoft => "Windows mstscax.dll",
        }
    }

    /// The system menu entry that chooses this control.
    pub(crate) const fn menu_label(self) -> &'static str {
        match self {
            Self::IronRdp => "Use the &IronRDP control",
            Self::Microsoft => "Use the &Windows mstscax.dll",
        }
    }

    pub(crate) fn from_switch_value(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|engine| engine.switch_value().eq_ignore_ascii_case(text.trim()))
    }

    /// Whether the control leaves the display of a failed connection to its container.
    ///
    /// The IronRDP control shows its own failure dialog unless its host asks to do so, and the shell asks.
    /// The Windows control never shows one.
    pub(crate) const fn needs_failure_opt_in(self) -> bool {
        matches!(self, Self::IronRdp)
    }

    /// Whether the shell draws the full-screen connection bar.
    ///
    /// The Windows control brings its own bar, whose buttons raise the same requests the shell serves.
    /// The IronRDP control has no bar.
    pub(crate) const fn shell_draws_connection_bar(self) -> bool {
        matches!(self, Self::IronRdp)
    }

    /// Creates the control and returns it as an `IMsRdpClient10`, together with what must outlive it.
    pub(crate) fn activate(self) -> Result<Hosted> {
        match self {
            Self::IronRdp => {
                let client = instantiate(ironrdpax::DllGetClassObject, &CLSID_IRONRDP_ACTIVEX)
                    .map_err(|error| explain("the IronRDP control could not be created", &error))?;
                Ok(Hosted {
                    client,
                    class: "IronRDP.ActiveX",
                    module: None,
                })
            }
            Self::Microsoft => activate_microsoft(),
        }
    }
}

impl fmt::Display for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A control that was just created, and the library that supplies its code.
pub(crate) struct Hosted {
    pub(crate) client: IDispatch,
    /// Which class of the library was created.
    pub(crate) class: &'static str,
    /// Dropped after every interface of `client`, because the library's code runs when they are released.
    pub(crate) module: Option<Module>,
}

/// A library loaded for the lifetime of the objects it created.
pub(crate) struct Module(HMODULE);

impl Module {
    fn load_from_system_folder(name: windows_core::PCWSTR) -> Result<Self> {
        // SAFETY: `name` is NUL-terminated; searching the system folder alone keeps a look-alike elsewhere from being picked.
        let handle = unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(|error| explain("mstscax.dll could not be loaded from the Windows system folder", &error))?;
        Ok(Self(handle))
    }

    fn class_object_entry(&self) -> Result<GetClassObject> {
        // SAFETY: the module is loaded for as long as `self` lives, and the name is NUL-terminated.
        let entry = unsafe { GetProcAddress(self.0, s!("DllGetClassObject")) }
            .ok_or_else(|| explain("mstscax.dll does not export DllGetClassObject", &Error::from_thread()))?;
        // SAFETY: `DllGetClassObject` has this signature by the COM contract, and every function pointer is pointer-sized.
        Ok(unsafe { core::mem::transmute::<unsafe extern "system" fn() -> isize, GetClassObject>(entry) })
    }

    /// Whether the library reports that it holds no object and no lock, as COM asks before unloading an in-process server.
    fn is_idle(&self) -> bool {
        // SAFETY: the module is loaded for as long as `self` lives, and the name is NUL-terminated.
        let Some(entry) = (unsafe { GetProcAddress(self.0, s!("DllCanUnloadNow")) }) else {
            return false;
        };
        // SAFETY: `DllCanUnloadNow` has this signature by the COM contract, and every function pointer is pointer-sized.
        let entry = unsafe { core::mem::transmute::<unsafe extern "system" fn() -> isize, CanUnloadNow>(entry) };
        // SAFETY: the entry point takes no argument and may be called at any time.
        unsafe { entry() == S_OK }
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        // UNTESTED: a library that reports itself busy stays loaded, and an idle one is unloaded after every interface of its objects is released.
        // Unloading while the library still runs code unmaps it under the process, so check `DllCanUnloadNow` before changing this.
        // A library that still counts objects or locks stays mapped for the rest of the process, which is how COM treats it.
        if self.is_idle() {
            // SAFETY: this is the reference taken by `LoadLibraryExW`, released once.
            // A failure only leaves the library loaded.
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
}

fn activate_microsoft() -> Result<Hosted> {
    let module = Module::load_from_system_folder(w!("mstscax.dll"))?;
    let entry = module.class_object_entry()?;
    let mut last = None;
    for (clsid, class) in MICROSOFT_CLASSES {
        match instantiate(entry, &clsid) {
            Ok(client) => {
                return Ok(Hosted {
                    client,
                    class,
                    module: Some(module),
                });
            }
            Err(error) => last = Some(error),
        }
    }
    let reason = last.map_or_else(|| String::from("no class was tried"), |error| error.message());
    Err(Error::new(
        windows::Win32::Foundation::E_NOINTERFACE,
        format!("mstscax.dll offers no Remote Desktop client control this program can use ({reason})"),
    ))
}

/// Creates the control from `get_class_object` and returns it as the `IMsRdpClient10` interface it is driven through.
fn instantiate(get_class_object: GetClassObject, clsid: &GUID) -> Result<IDispatch> {
    let mut raw = ptr::null_mut();
    // SAFETY: both identifiers outlive the call and `raw` receives one factory reference.
    unsafe { get_class_object(clsid, &IClassFactory::IID, &mut raw) }.ok()?;
    // SAFETY: a successful call transferred ownership of one `IClassFactory` reference.
    let factory = unsafe { IClassFactory::from_raw(raw) };
    // SAFETY: the factory is a live in-process object and there is no outer unknown.
    let unknown: IUnknown = unsafe { factory.CreateInstance(None)? };
    let mut client10 = ptr::null_mut();
    // SAFETY: `client10` receives one interface reference on success.
    unsafe { unknown.query(&IID_IMSRDPCLIENT10, &mut client10) }.ok()?;
    // SAFETY: a successful query transferred ownership of one reference, and `IMsRdpClient10` derives from `IDispatch`.
    // Late-bound calls then reach the dispatch implementation of the interface the control is driven through.
    Ok(unsafe { IDispatch::from_raw(client10) })
}

fn explain(what: &str, error: &Error) -> Error {
    Error::new(error.code(), format!("{what}: {}", error.message()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_are_named_by_their_switch_value_in_any_case() {
        assert_eq!(Engine::from_switch_value("IronRDP"), Some(Engine::IronRdp));
        assert_eq!(Engine::from_switch_value(" mstscax "), Some(Engine::Microsoft));
        assert_eq!(Engine::from_switch_value("mstsc"), None);
        for engine in Engine::ALL {
            assert_eq!(Engine::from_switch_value(engine.switch_value()), Some(engine));
        }
    }

    #[test]
    fn the_linked_control_answers_the_interface_the_shell_drives_it_through() {
        // oracle: the control's registration, whose version-independent ProgID is IronRDP.ActiveX (crates/ironrdp-activex/src/registration.rs).
        let hosted = Engine::IronRdp.activate().expect("the linked control is created");
        assert!(hosted.module.is_none());
        assert_eq!(hosted.class, "IronRDP.ActiveX");
    }
}
