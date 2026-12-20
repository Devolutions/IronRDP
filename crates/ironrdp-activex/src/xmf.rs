//! Optional Cadeau WebM encoder, using the C ABI from MsRdpEx/VideoRecorder.h.

use core::ffi::c_void;
use core::{mem, ptr, slice};
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_core::{Error, HSTRING, PCSTR, Result};

type Handle = *mut c_void;

struct Library(HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

// XMF exports are cdecl, including on x86.
// Resolve the full ABI before allocating any handles.
macro_rules! exports {
    ($($field:ident: $symbol:literal => $signature:ty),+ $(,)?) => {
        pub(super) struct Api {
            _library: Library,
            $($field: $signature,)+
        }

        impl Api {
            pub(super) fn load() -> Result<Self> {
                let path = match std::env::var_os("MSRDPEX_XMF_DLL") {
                    Some(path) => PathBuf::from(path),
                    None => PathBuf::from(crate::registration::module_path()?).with_file_name("xmf.dll"),
                };
                if !path.is_absolute() {
                    return Err(Error::from_hresult(E_INVALIDARG));
                }
                let library = Library(unsafe {
                    LoadLibraryExW(&HSTRING::from(path.as_os_str()), None,
                        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)?
                });
                Ok(Self {
                    $($field: {
                        let address = unsafe { GetProcAddress(library.0, PCSTR($symbol.as_ptr().cast())) }
                            .ok_or_else(|| Error::from_hresult(E_NOTIMPL))?;
                        unsafe { mem::transmute::<unsafe extern "system" fn() -> isize, $signature>(address) }
                    },)+
                    _library: library,
                })
            }
        }
    };
}

exports! {
    new: c"XmfRecorder_New" => unsafe extern "C" fn() -> Handle,
    free: c"XmfRecorder_Free" => unsafe extern "C" fn(Handle),
    init: c"XmfRecorder_Init" => unsafe extern "C" fn(Handle) -> bool,
    uninit: c"XmfRecorder_Uninit" => unsafe extern "C" fn(Handle),
    set_buffer: c"XmfRecorder_SetBipBuffer" => unsafe extern "C" fn(Handle, Handle),
    set_size: c"XmfRecorder_SetFrameSize" => unsafe extern "C" fn(Handle, u32, u32),
    set_quality: c"XmfRecorder_SetVideoQuality" => unsafe extern "C" fn(Handle, u32),
    set_fps: c"XmfRecorder_SetFrameRate" => unsafe extern "C" fn(Handle, u32),
    update: c"XmfRecorder_UpdateFrame" => unsafe extern "C" fn(Handle, *mut u8, u32, u32, u32, u32, u32),
    get_timeout: c"XmfRecorder_GetTimeout" => unsafe extern "C" fn(Handle) -> u32,
    timeout: c"XmfRecorder_Timeout" => unsafe extern "C" fn(Handle),
    new_buffer: c"XmfBipBuffer_New" => unsafe extern "C" fn(usize) -> Handle,
    free_buffer: c"XmfBipBuffer_Free" => unsafe extern "C" fn(Handle),
    reserve: c"XmfBipBuffer_ReadTryReserve" => unsafe extern "C" fn(Handle, usize, *mut usize) -> *mut u8,
    commit: c"XmfBipBuffer_ReadCommit" => unsafe extern "C" fn(Handle, usize),
}

pub(super) struct Encoder {
    api: Api,
    context: Handle,
    buffer: Handle,
    initialized: bool,
    pub(super) size: (u16, u16),
    output: Box<dyn io::Write>,
}

impl Encoder {
    pub(super) fn new(size: (u16, u16), quality: u32, fps: u32, output: Box<dyn io::Write>) -> Result<Self> {
        let api = Api::load()?;
        let context = unsafe { (api.new)() };
        if context.is_null() {
            return Err(Error::from_hresult(E_OUTOFMEMORY));
        }
        let mut encoder = Self {
            api,
            context,
            buffer: ptr::null_mut(),
            initialized: false,
            size,
            output,
        };
        let api = &encoder.api;
        encoder.buffer = unsafe { (api.new_buffer)(16 * 1024 * 1024) };
        if encoder.buffer.is_null() {
            return Err(Error::from_hresult(E_OUTOFMEMORY));
        }
        unsafe {
            (api.set_buffer)(context, encoder.buffer);
            (api.set_size)(context, size.0.into(), size.1.into());
            (api.set_quality)(context, quality);
            if fps != 0 {
                (api.set_fps)(context, fps);
            }
            if !(api.init)(context) {
                return Err(Error::from_hresult(E_FAIL));
            }
        }
        encoder.initialized = true;
        Ok(encoder)
    }

    pub(super) fn update(&mut self, pixels: &mut [u8]) -> io::Result<()> {
        let (width, height) = (u32::from(self.size.0), u32::from(self.size.1));
        if pixels.len() as u64 != u64::from(width) * u64::from(height) * 4 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        unsafe { (self.api.update)(self.context, pixels.as_mut_ptr(), 0, 0, width, height, width * 4) };
        self.drain()
    }

    pub(super) fn timeout(&self) -> Duration {
        let millis = unsafe { (self.api.get_timeout)(self.context) };
        Duration::from_millis(u64::from(millis))
    }

    pub(super) fn flush_pending(&mut self) -> io::Result<()> {
        unsafe { (self.api.timeout)(self.context) };
        self.drain()
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        self.flush_pending()?;
        unsafe { (self.api.uninit)(self.context) };
        self.initialized = false;
        self.drain()?;
        self.output.flush()
    }

    fn drain(&mut self) -> io::Result<()> {
        loop {
            let mut len = 0;
            let bytes = unsafe { (self.api.reserve)(self.buffer, 0, &mut len) };
            if bytes.is_null() || len == 0 {
                return Ok(());
            }
            // The contiguous reservation stays valid until the matching commit.
            self.output.write_all(unsafe { slice::from_raw_parts(bytes, len) })?;
            unsafe { (self.api.commit)(self.buffer, len) };
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            if self.initialized {
                (self.api.uninit)(self.context);
            }
            (self.api.free)(self.context);
            if !self.buffer.is_null() {
                (self.api.free_buffer)(self.buffer);
            }
        }
    }
}
