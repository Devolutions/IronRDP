//! Late-bound access to the members of the control's `IMsRdpClient10` dual interface.
//!
//! The control serves every published member through `IDispatch` with the published DISPIDs, so a name lookup reaches the same vtable function an early-bound caller would.

use core::mem::ManuallyDrop;
use core::ptr;

use windows::Win32::Foundation::{DISP_E_EXCEPTION, E_INVALIDARG};
use windows::Win32::Globalization::LOCALE_USER_DEFAULT;
use windows::Win32::System::Com::{
    DISPATCH_FLAGS, DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS, EXCEPINFO, IDispatch,
};
use windows::Win32::System::Variant::VARIANT;
use windows_core::{Error, GUID, HRESULT, HSTRING, PCWSTR, Result};

const DISPID_PROPERTYPUT: i32 = -3;

#[derive(Clone)]
pub(crate) struct Automation(IDispatch);

impl Automation {
    pub(crate) fn new(dispatch: IDispatch) -> Self {
        Self(dispatch)
    }

    pub(crate) fn get(&self, name: &str) -> Result<VARIANT> {
        self.invoke(name, DISPATCH_PROPERTYGET, &mut [])
    }

    pub(crate) fn put(&self, name: &str, value: impl Into<VARIANT>) -> Result<()> {
        self.invoke(name, DISPATCH_PROPERTYPUT, &mut [value.into()]).map(drop)
    }

    pub(crate) fn call(&self, name: &str, arguments: &mut [VARIANT]) -> Result<VARIANT> {
        self.invoke(name, DISPATCH_METHOD, arguments)
    }

    /// Returns a settings object such as `AdvancedSettings4`.
    pub(crate) fn object(&self, name: &str) -> Result<Self> {
        let variant = self.get(name)?;
        let dispatch = IDispatch::try_from(&variant)?;
        Ok(Self(dispatch))
    }

    fn invoke(&self, name: &str, flags: DISPATCH_FLAGS, arguments: &mut [VARIANT]) -> Result<VARIANT> {
        let wide = HSTRING::from(name);
        let names = [PCWSTR(wide.as_ptr())];
        let mut dispid = 0;
        // SAFETY: `names` holds one NUL-terminated string that outlives the call, and `dispid` receives one identifier.
        unsafe {
            self.0
                .GetIDsOfNames(&GUID::zeroed(), names.as_ptr(), 1, LOCALE_USER_DEFAULT, &mut dispid)?;
        }

        // Automation passes positional arguments right to left.
        arguments.reverse();
        let mut property_put = DISPID_PROPERTYPUT;
        let is_put = flags == DISPATCH_PROPERTYPUT;
        let parameters = DISPPARAMS {
            rgvarg: if arguments.is_empty() {
                ptr::null_mut()
            } else {
                arguments.as_mut_ptr()
            },
            rgdispidNamedArgs: if is_put { &mut property_put } else { ptr::null_mut() },
            cArgs: u32::try_from(arguments.len()).map_err(|_| Error::from(E_INVALIDARG))?,
            cNamedArgs: u32::from(is_put),
        };
        let mut result = VARIANT::default();
        let mut exception = EXCEPINFO::default();
        // SAFETY: `parameters` points at `arguments` and `property_put`, and the result and exception records are valid for writes.
        let outcome = unsafe {
            self.0.Invoke(
                dispid,
                &GUID::zeroed(),
                LOCALE_USER_DEFAULT,
                flags,
                &parameters,
                Some(&mut result),
                Some(&mut exception),
                None,
            )
        };
        // The callee allocated these strings, so they must be released on every path.
        let description = ManuallyDrop::into_inner(exception.bstrDescription);
        drop(ManuallyDrop::into_inner(exception.bstrSource));
        drop(ManuallyDrop::into_inner(exception.bstrHelpFile));
        match outcome {
            Ok(()) => Ok(result),
            Err(error) if error.code() == DISP_E_EXCEPTION => {
                let code = if exception.scode == 0 {
                    error.code()
                } else {
                    HRESULT(exception.scode)
                };
                // Some controls refuse a call without saying why, which would leave only the member name.
                let reason = if description.is_empty() {
                    format!("the control refused it ({:#010X})", code.0.cast_unsigned())
                } else {
                    description.to_string()
                };
                Err(Error::new(code, format!("{name}: {reason}")))
            }
            Err(error) => Err(Error::new(error.code(), format!("{name}: {}", error.message()))),
        }
    }
}
