#![cfg_attr(windows, windows_subsystem = "windows")]

mod activex;
mod art;
mod automation;
mod bar;
mod cli;
mod credentials;
mod dialog;
mod dialogs;
mod engine;
mod events;
mod files;
mod form;
mod holder;
mod profile;
mod reasons;
mod resize;
mod saved;
mod session;
mod site;
mod store;
mod tsc;
mod ui;
mod win;
mod winui;

use core::error::Error;
use std::process::ExitCode;

use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows_core::{HSTRING, w};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // The windowed subsystem has no console, so a failed start would otherwise leave no trace.
            // SAFETY: both strings outlive the call, and there is no owner window.
            unsafe {
                MessageBoxW(
                    None,
                    &HSTRING::from(error.to_string()),
                    w!("IronRDP Remote Desktop Connection"),
                    MB_OK | MB_ICONERROR,
                );
            }
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let command = cli::Command::parse(
        std::env::args_os()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned()),
    )
    .map_err(|error| format!("{error}\n\n{}", cli::USAGE))?;
    if !command.unsupported.is_empty() {
        return Err(format!(
            "This client has no equivalent of {}, so nothing was started.",
            command.unsupported.join(", ")
        )
        .into());
    }
    winui::init_common_controls()?;
    // The control is an apartment-threaded object, so it must live on the thread that runs the window's message loop.
    // SAFETY: this is the first COM call on the process's only UI thread.
    unsafe { OleInitialize(None) }?;
    let result = ui::run(command);
    // UNTESTED: every control and holder is dropped before `OleUninitialize` runs.
    // A control released after it leaves its window and worker threads behind, which only shows as a hang or crash at exit.
    // When changing `ui::run`, check that closing the window during a live session still exits the process.
    // SAFETY: balances the successful `OleInitialize` above, after the UI has released every control.
    unsafe { OleUninitialize() };
    Ok(result?)
}
