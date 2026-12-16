#[cfg(feature = "runtime")]
mod audio;
#[cfg(feature = "runtime")]
mod camera;
pub mod chrome;
#[cfg(feature = "runtime")]
pub mod clipboard;
#[cfg(feature = "runtime")]
mod cursor;
pub mod damage;
pub mod download;
pub mod files;
pub mod model;
pub mod origin;
pub mod platform;
pub mod print;
pub mod prompt;
pub mod save;
pub mod upload;

#[cfg(feature = "runtime")]
mod app;
#[cfg(feature = "device-simulator")]
mod device_simulator;
#[cfg(feature = "runtime")]
mod egfx;
#[cfg(feature = "runtime")]
mod frames;
#[cfg(feature = "runtime")]
mod input;
#[cfg(feature = "runtime")]
mod local;
#[cfg(feature = "runtime")]
mod location;
#[cfg(feature = "runtime")]
mod lottie;
#[cfg(feature = "runtime")]
mod native;
#[cfg(feature = "runtime")]
mod patched_runtime;
#[cfg(feature = "runtime")]
mod pointer;
#[cfg(feature = "runtime")]
mod private_clipboard;
#[cfg(feature = "runtime")]
mod prompt_channel;
#[cfg(feature = "runtime")]
mod pump;
#[cfg(feature = "runtime")]
mod rdp;
#[cfg(feature = "runtime")]
mod remote_devices;
#[cfg(feature = "runtime")]
mod sound;
#[cfg(feature = "runtime")]
mod stats;
#[cfg(feature = "runtime")]
mod webauthn;

/// Takes the logon password out of the environment so CEF's child processes do not inherit it.
///
/// # Safety
///
/// No other thread may read or write the environment while this runs.
#[cfg(all(feature = "runtime", not(windows)))]
pub unsafe fn take_env_password() {
    // SAFETY: forwarded to the caller.
    unsafe { app::take_env_password() }
}

#[cfg(all(feature = "runtime", not(windows)))]
pub fn run() -> anyhow::Result<()> {
    app::run(cef::args::Args::new().as_main_args(), std::ptr::null_mut())
}

#[cfg(all(feature = "runtime", windows))]
#[unsafe(export_name = "RunConsoleMain")]
// UNTESTED: Windows must enter through bootstrapc.exe with its sandbox context intact.
// The bootstrap owns sandbox initialization; verify renderer sandboxing and orderly shutdown on Windows.
unsafe extern "C" fn run_console_main(
    _argc: std::ffi::c_int,
    _argv: *mut *mut std::ffi::c_char,
    sandbox_info: *mut std::ffi::c_void,
    _version_info: *mut std::ffi::c_void,
) -> i32 {
    if sandbox_info.is_null() {
        eprintln!("Windows CEF requires sandbox information from the bootstrap executable");
        return 1;
    }
    // SAFETY: `RunConsoleMain` is single-threaded before `cef::execute_process` or Tokio starts,
    // and runs in both the Windows browser process and every child subprocess.
    unsafe {
        std::env::set_var("TZ", "UTC");
        std::env::set_var("CEF_ISOLATE_TIMEZONE", "1");
        app::take_env_password();
    }
    let args = cef::args::Args::new();
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let code = cef::execute_process(Some(args.as_main_args()), None::<&mut cef::App>, sandbox_info.cast());
    if 0 <= code {
        return code;
    }
    match app::run(args.as_main_args(), sandbox_info.cast()) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    }
}
