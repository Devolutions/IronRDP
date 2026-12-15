//! Easy Print ([MS-RDPEXPS]) handlers backed by the local printer drivers.
//!
//! The server's Easy Print driver forwards print ticket and driver calls for each redirected printer over the `TSVCTKT`
//! and `XPSRD` dynamic channels. [`WindowsPrintTicketHandler`] answers the print ticket calls with the print ticket
//! provider of `prntvpt.dll`, and [`WindowsPrinterDriverHandler`] answers the driver calls with `DocumentPropertiesW`,
//! `DeviceCapabilitiesW` and the driver's properties dialogs.
//! Both find the local queue behind the server's `ClientPrinterId` in an [`EasyPrintPrinters`] table, which the client
//! fills with the printers it announces on the device redirection channel.
//!
//! [MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/

mod driver;
mod stream;
mod ticket;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::DEVMODEW;
use windows::Win32::Graphics::Printing::{
    ClosePrinter, DocumentPropertiesW, OpenPrinterW, PRINTER_ACCESS_USE, PRINTER_ALL_ACCESS, PRINTER_DEFAULTSW,
    PRINTER_HANDLE,
};
use windows::core::PCWSTR;

pub use driver::{PropertiesDialogCompletion, PropertiesDialogOutcome, WindowsPrinterDriverHandler};
pub use ticket::WindowsPrintTicketHandler;

/// `DM_OUT_BUFFER` mode of `DocumentProperties`.
const DM_OUT_BUFFER: u32 = 2;
/// `DM_IN_PROMPT` mode of `DocumentProperties`.
const DM_IN_PROMPT: u32 = 4;
/// `DM_IN_BUFFER` mode of `DocumentProperties`.
const DM_IN_BUFFER: u32 = 8;

/// Offset of `dmSize` in `DEVMODEW`, after the 32-character `dmDeviceName`, `dmSpecVersion` and `dmDriverVersion`.
const DEVMODE_SIZE_OFFSET: usize = 32 * 2 /* dmDeviceName */ + 2 /* dmSpecVersion */ + 2 /* dmDriverVersion */;
/// Offset of `dmFields` in `DEVMODEW`.
const DEVMODE_FIELDS_OFFSET: usize = DEVMODE_SIZE_OFFSET + 2 /* dmSize */ + 2 /* dmDriverExtra */;

/// Local queue names of the printers redirected with Easy Print, by the DeviceId they were announced with.
///
/// Clones share one table.
#[derive(Clone, Debug, Default)]
pub struct EasyPrintPrinters(Arc<Mutex<HashMap<u32, String>>>);

impl EasyPrintPrinters {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the table with the printers of a new connection.
    pub fn set(&self, printers: impl IntoIterator<Item = (u32, String)>) {
        let mut table = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        table.clear();
        table.extend(printers);
    }

    /// Returns the local queue name of the printer announced with `device_id`.
    pub fn queue_name(&self, device_id: u32) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&device_id)
            .cloned()
    }
}

/// Returns the byte length of the `DEVMODEW` at the start of `devmode`, or `None` when it does not fit.
///
/// A `DEVMODEW` spans `dmSize + dmDriverExtra` bytes, and drivers read that many, so a server DEVMODE whose header claims
/// more than the bytes it carries must not reach them.
pub fn devmode_len(devmode: &[u8]) -> Option<usize> {
    let header = devmode.get(DEVMODE_SIZE_OFFSET..DEVMODE_FIELDS_OFFSET + 4 /* dmFields */)?;
    let size = usize::from(u16::from_le_bytes([header[0], header[1]]));
    let driver_extra = usize::from(u16::from_le_bytes([header[2], header[3]]));
    let len = size + driver_extra;
    (DEVMODE_FIELDS_OFFSET + 4 <= size && len <= devmode.len()).then_some(len)
}

/// Returns `dmFields` of a DEVMODE that [`devmode_len`] accepts.
fn devmode_fields(devmode: &[u8]) -> Option<u32> {
    devmode_len(devmode)?;
    let fields = devmode.get(DEVMODE_FIELDS_OFFSET..DEVMODE_FIELDS_OFFSET + 4)?;
    Some(u32::from_le_bytes([fields[0], fields[1], fields[2], fields[3]]))
}

/// Returns the driver's private namespace URI declared on the root element of a print capabilities document.
///
/// The Print Schema namespaces and the XML Schema namespaces are skipped, so what is left belongs to the driver, such as
/// `http://www.hp.com/printschema/2005`. Returns `None` when the document declares no other namespace.
pub fn device_namespace(capabilities: &[u8]) -> Option<String> {
    let text = decode_xml_text(capabilities)?;
    // The root element is the first element that is not a declaration, a processing instruction or a comment.
    let mut rest = text.as_str();
    let root = loop {
        let start = rest.find('<')?;
        rest = &rest[start..];
        if rest.starts_with("<?") || rest.starts_with("<!") {
            rest = &rest[rest.find('>')? + 1..];
            continue;
        }
        break &rest[..rest.find('>')?];
    };

    let mut attributes = root;
    while let Some(position) = attributes.find("xmlns") {
        attributes = &attributes[position + "xmlns".len()..];
        let Some(value_start) = attributes.find(['"', '\'']) else {
            break;
        };
        let quote = attributes[value_start..].chars().next()?;
        let value = &attributes[value_start + 1..];
        let value_end = value.find(quote)?;
        let uri = &value[..value_end];
        attributes = &value[value_end + 1..];
        if !is_standard_namespace(uri) {
            return Some(uri.to_owned());
        }
    }
    return None;

    fn is_standard_namespace(uri: &str) -> bool {
        uri.starts_with("http://schemas.microsoft.com/windows/") || uri.starts_with("http://www.w3.org/")
    }
}

/// Decodes an XML document in UTF-8, or in UTF-16LE when it starts with that byte order mark.
fn decode_xml_text(bytes: &[u8]) -> Option<String> {
    if let Some(utf16) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units = utf16.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
        return char::decode_utf16(units).collect::<Result<String, _>>().ok();
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    core::str::from_utf8(bytes).ok().map(str::to_owned)
}

/// Converts a Windows error into the HRESULT carried on the wire.
fn hresult(error: &windows::core::Error) -> u32 {
    u32::from_ne_bytes(error.code().0.to_ne_bytes())
}

/// HRESULT for a printer the client did not announce, or a queue that is gone: `HRESULT_FROM_WIN32(ERROR_INVALID_PRINTER_NAME)`.
const E_INVALID_PRINTER_NAME: u32 = 0x8007_0709;

/// Copies `bytes` into a buffer aligned for a `DEVMODEW`.
fn aligned_copy(bytes: &[u8]) -> Vec<u64> {
    let mut buffer = vec![0u64; bytes.len().div_ceil(8)];
    // SAFETY: The buffer holds at least `bytes.len()` bytes and does not overlap `bytes`.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.as_mut_ptr().cast::<u8>(), bytes.len()) };
    buffer
}

/// Returns the first `len` bytes of an aligned buffer.
fn aligned_bytes(buffer: &[u64], len: usize) -> Vec<u8> {
    let len = len.min(buffer.len() * 8);
    // SAFETY: The buffer holds at least `len` initialized bytes.
    unsafe { core::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), len) }.to_vec()
}

/// An open printer handle, closed on drop.
struct OpenedPrinter {
    handle: PRINTER_HANDLE,
    name: Vec<u16>,
}

// SAFETY: A printer handle may be used from any thread; each `OpenedPrinter` has one owner at a time.
unsafe impl Send for OpenedPrinter {}

impl OpenedPrinter {
    /// Opens the queue named `name`, with administrative rights when `administer` is set.
    fn open(name: &str, administer: bool) -> windows::core::Result<Self> {
        let name = wide_nul(name);
        let mut handle = PRINTER_HANDLE::default();
        let defaults = PRINTER_DEFAULTSW {
            pDatatype: windows::core::PWSTR::null(),
            pDevMode: core::ptr::null_mut(),
            DesiredAccess: if administer {
                PRINTER_ALL_ACCESS
            } else {
                PRINTER_ACCESS_USE
            },
        };
        // SAFETY: `name` is NUL-terminated, `handle` is writable and `defaults` outlives the call.
        unsafe { OpenPrinterW(PCWSTR(name.as_ptr()), &mut handle, Some(&defaults)) }?;
        Ok(Self { handle, name })
    }

    fn name(&self) -> PCWSTR {
        PCWSTR(self.name.as_ptr())
    }

    /// Calls `DocumentPropertiesW` and returns its result with the output DEVMODE, if one was requested.
    ///
    /// `input` must be a DEVMODE that [`devmode_len`] accepts.
    fn document_properties(&self, owner: Option<HWND>, input: Option<&[u8]>, mode: u32) -> (i32, Vec<u8>) {
        // SAFETY: A zero mode only returns the size of the driver's DEVMODE.
        let size = unsafe { DocumentPropertiesW(owner, self.handle, self.name(), None, None, 0) };
        let Ok(size) = usize::try_from(size) else {
            return (size, Vec::new());
        };
        let input = input.map(aligned_copy);
        let mut output = vec![0u64; size.div_ceil(8)];
        let wants_output = mode & DM_OUT_BUFFER != 0 && size != 0;
        // SAFETY: The output buffer holds `size` writable bytes, the size the driver asked for, and the input holds a
        // DEVMODE whose header fits its bytes; both are aligned for a DEVMODEW.
        let result = unsafe {
            DocumentPropertiesW(
                owner,
                self.handle,
                self.name(),
                wants_output.then(|| output.as_mut_ptr().cast::<DEVMODEW>()),
                input.as_ref().map(|input| input.as_ptr().cast::<DEVMODEW>()),
                if wants_output { mode } else { mode & !DM_OUT_BUFFER },
            )
        };
        let output = if wants_output && 0 <= result {
            aligned_bytes(&output, size)
        } else {
            Vec::new()
        };
        (result, output)
    }
}

impl Drop for OpenedPrinter {
    fn drop(&mut self) {
        // SAFETY: The handle is owned and closed exactly once.
        if let Err(error) = unsafe { ClosePrinter(self.handle) } {
            tracing::warn!(%error, "Failed to close an Easy Print printer handle");
        }
    }
}

/// Returns the default DEVMODE of the queue named `printer`.
fn default_devmode(printer: &str) -> Option<Vec<u8>> {
    let printer = OpenedPrinter::open(printer, false).ok()?;
    let (result, devmode) = printer.document_properties(None, None, DM_OUT_BUFFER);
    (0 <= result && !devmode.is_empty()).then_some(devmode)
}

/// Returns a NUL-terminated UTF-16 copy of `value`.
fn wide_nul(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(core::iter::once(0)).collect()
}
