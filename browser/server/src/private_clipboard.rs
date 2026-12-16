//! Calls into the process-private clipboard exported by a patched CEF runtime.
//!
//! Stock CEF does not export these functions; [`PrivateClipboard::load`] fails there.
//! Every call must run on the CEF UI thread, which is the thread pumping `do_message_loop_work`.

use std::ffi::{CString, c_char, c_int};
use std::path::Path;

use anyhow::Context as _;

use crate::clipboard::{MAX_BYTES, Snapshot};
use crate::patched_runtime::Library;

/// Command-line switch that makes the patched runtime install its in-memory clipboard.
pub const SWITCH: &str = "isolated-clipboard";

const TEXT: c_int = 0;
const HTML: c_int = 1;
const PNG: c_int = 2;
const ABSENT: i64 = -1;

type Enabled = unsafe extern "C" fn() -> c_int;
type Generation = unsafe extern "C" fn() -> i64;
type Read = unsafe extern "C" fn(c_int, *mut u8, usize) -> i64;
type Write =
    unsafe extern "C" fn(*const u8, usize, *const u8, usize, *const u8, usize, *const *const c_char, usize) -> c_int;

pub struct PrivateClipboard {
    generation: Generation,
    read: Read,
    write: Write,
    /// Generation of the last snapshot read or written here.
    seen: i64,
}

impl PrivateClipboard {
    /// Resolves the patched runtime's exports and checks the private clipboard is installed.
    ///
    /// The returned functions stay valid while the CEF runtime remains loaded.
    pub fn load() -> anyhow::Result<Self> {
        let library = Library::open()?;
        // UNTESTED: The item-write export must differ from older write exports so incompatible ABIs fail at startup.
        // Recheck the export name and signature in isolated-clipboard.patch when changing this binding.
        // SAFETY: Each name is resolved to the signature the patched runtime declares for it.
        let (enabled, generation, read, write) = unsafe {
            (
                library.symbol::<Enabled>(c"cef_isolated_clipboard_enabled")?,
                library.symbol::<Generation>(c"cef_isolated_clipboard_generation")?,
                library.symbol::<Read>(c"cef_isolated_clipboard_read")?,
                library.symbol::<Write>(c"cef_isolated_clipboard_write_item")?,
            )
        };
        // SAFETY: The caller runs on the CEF UI thread after initialization.
        anyhow::ensure!(
            unsafe { enabled() } == 1,
            "the CEF runtime did not install its private clipboard"
        );
        let mut clipboard = Self {
            generation,
            read,
            write,
            seen: 0,
        };
        clipboard.seen = clipboard.current_generation()?;
        Ok(clipboard)
    }

    fn current_generation(&self) -> anyhow::Result<i64> {
        // SAFETY: The function takes no arguments and runs on the CEF UI thread.
        let generation = unsafe { (self.generation)() };
        anyhow::ensure!(0 <= generation, "private clipboard generation failed with {generation}");
        Ok(generation)
    }

    /// Returns the browser's clipboard if a page changed it since the last call or write.
    pub fn take_change(&mut self) -> anyhow::Result<Option<Snapshot>> {
        let generation = self.current_generation()?;
        if generation == self.seen {
            return Ok(None);
        }
        self.seen = generation;
        let snapshot = Snapshot {
            text: self
                .read_kind(TEXT)?
                .map(String::from_utf8)
                .transpose()
                .context("private clipboard text is not valid UTF-8")?,
            html: self
                .read_kind(HTML)?
                .map(String::from_utf8)
                .transpose()
                .context("private clipboard HTML is not valid UTF-8")?,
            png: self.read_kind(PNG)?,
        };
        Ok(Some(snapshot))
    }

    /// The text on the browser's clipboard, such as the client's after redirection.
    pub fn text(&self) -> anyhow::Result<Option<String>> {
        self.read_kind(TEXT)?
            .map(String::from_utf8)
            .transpose()
            .context("private clipboard text is not valid UTF-8")
    }

    fn read_kind(&self, kind: c_int) -> anyhow::Result<Option<Vec<u8>>> {
        // SAFETY: A null buffer with zero capacity only queries the length.
        let length = unsafe { (self.read)(kind, std::ptr::null_mut(), 0) };
        if length == ABSENT {
            return Ok(None);
        }
        let length =
            usize::try_from(length).map_err(|_| anyhow::anyhow!("private clipboard read failed with {length}"))?;
        if MAX_BYTES < length {
            tracing::debug!(kind, length, "Ignored oversized browser clipboard representation");
            return Ok(None);
        }
        let mut bytes = vec![0; length];
        // SAFETY: The buffer is writable for `length` bytes.
        let copied = unsafe { (self.read)(kind, bytes.as_mut_ptr(), bytes.len()) };
        // The clipboard cannot change between the two calls because both run on the UI thread.
        anyhow::ensure!(
            usize::try_from(copied) == Ok(length),
            "private clipboard changed during a read"
        );
        Ok(Some(bytes))
    }

    /// Replaces the browser's clipboard with client content and files.
    pub fn write(&mut self, snapshot: &Snapshot, files: &[&Path]) -> anyhow::Result<()> {
        fn parts(bytes: Option<&[u8]>) -> (*const u8, usize) {
            bytes.map_or((std::ptr::null(), 0), |bytes| (bytes.as_ptr(), bytes.len()))
        }
        let (text, text_length) = parts(snapshot.text.as_deref().map(str::as_bytes));
        let (html, html_length) = parts(snapshot.html.as_deref().map(str::as_bytes));
        let (png, png_length) = parts(snapshot.png.as_deref());
        let paths = files
            .iter()
            .map(|path| {
                let path = path.to_str().context("clipboard file path is not UTF-8")?;
                Ok(CString::new(path)?)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let pointers: Vec<_> = paths.iter().map(|path| path.as_ptr()).collect();
        let file_pointer = if pointers.is_empty() {
            std::ptr::null()
        } else {
            pointers.as_ptr()
        };
        // SAFETY: Non-null buffers are readable for their lengths and file pointers are NUL-terminated.
        let status = unsafe {
            (self.write)(
                text,
                text_length,
                html,
                html_length,
                png,
                png_length,
                file_pointer,
                pointers.len(),
            )
        };
        anyhow::ensure!(status == 0, "private clipboard write failed with {status}");
        self.seen = self.current_generation()?;
        Ok(())
    }
}
