//! Opening and saving `.rdp` files from the dialog using native Windows Shell file dialogs.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FileOpenDialog, FileSaveDialog,
    IFileDialog, IFileOpenDialog, IFileSaveDialog, SIGDN_FILESYSPATH,
};
use windows_core::{HRESULT, Result, w};

use crate::dialogs;
use crate::store;
use crate::ui::Shell;

const FILTER: [COMDLG_FILTERSPEC; 1] = [COMDLG_FILTERSPEC {
    pszName: w!("RDP Files (*.rdp)"),
    pszSpec: w!("*.rdp"),
}];

fn pick_path(dialog: &IFileDialog, owner: HWND) -> Result<Option<PathBuf>> {
    // SAFETY: `owner` is a live window on this STA thread.
    match unsafe { dialog.Show(Some(owner)) } {
        Ok(()) => {}
        Err(error) if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => return Ok(None),
        Err(error) => return Err(error),
    }
    // SAFETY: `Show` succeeded so a result item is available.
    let item = unsafe { dialog.GetResult()? };
    // SAFETY: requests a newly allocated file-system path string.
    let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? };
    // SAFETY: `raw` is a valid NUL-terminated UTF-16 buffer allocated by COM.
    let slice = unsafe { raw.as_wide() };
    let path = PathBuf::from(OsString::from_wide(slice));
    // SAFETY: frees the COM task-memory buffer returned by `GetDisplayName`.
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(Some(path))
}

fn pick_save(owner: HWND) -> Result<Option<PathBuf>> {
    // SAFETY: COM is initialized on the UI thread; `FileSaveDialog` is an in-process system class.
    let dialog: IFileSaveDialog = unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)? };
    // SAFETY: `dialog` is live.
    let options = unsafe { dialog.GetOptions()? };
    // SAFETY: `dialog` is live.
    unsafe { dialog.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_OVERWRITEPROMPT)? };
    // SAFETY: `dialog` is live and title is a static literal.
    unsafe { dialog.SetTitle(w!("Save As"))? };
    // SAFETY: `dialog` is live and `FILTER` is static.
    unsafe { dialog.SetFileTypes(&FILTER)? };
    // SAFETY: `dialog` is live and extension is a static literal.
    unsafe { dialog.SetDefaultExtension(w!("rdp"))? };
    // SAFETY: `dialog` is live and file name is a static literal.
    unsafe { dialog.SetFileName(w!("Default.rdp"))? };
    pick_path(&dialog.into(), owner)
}

fn pick_open(owner: HWND) -> Result<Option<PathBuf>> {
    // SAFETY: COM is initialized on the UI thread; `FileOpenDialog` is an in-process system class.
    let dialog: IFileOpenDialog = unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)? };
    // SAFETY: `dialog` is live.
    let options = unsafe { dialog.GetOptions()? };
    // SAFETY: `dialog` is live.
    unsafe { dialog.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_FILEMUSTEXIST)? };
    // SAFETY: `dialog` is live and title is a static literal.
    unsafe { dialog.SetTitle(w!("Open"))? };
    // SAFETY: `dialog` is live and `FILTER` is static.
    unsafe { dialog.SetFileTypes(&FILTER)? };
    // SAFETY: `dialog` is live and extension is a static literal.
    unsafe { dialog.SetDefaultExtension(w!("rdp"))? };
    pick_path(&dialog.into(), owner)
}

/// Writes the dialog's settings to the file they were last saved to, or to `Default.rdp` when they came from it, as `mstsc` does.
///
/// Public mode leaves `Default.rdp` alone and asks for a file instead.
pub(crate) fn save(shell: &Rc<Shell>) {
    let known = shell.profile_path.borrow().clone();
    match known {
        Some(path) => write(shell, &path),
        None => match shell.default_path.clone().filter(|_| !shell.public) {
            Some(path) => write_default(shell, &path),
            None => save_as(shell),
        },
    }
}

fn write_default(shell: &Rc<Shell>, path: &Path) {
    let written = shell
        .form
        .to_profile()
        .map_err(|error| format!("The computer name could not be read: {}", error.message()))
        .and_then(|profile| {
            store::write_default(path, &profile)
                .map_err(|error| format!("{} could not be saved: {error}", path.display()))
        });
    if let Err(message) = written {
        dialogs::message(shell, &message);
    }
}

pub(crate) fn save_as(shell: &Rc<Shell>) {
    let Some(owner) = shell.window_handle() else {
        return;
    };
    match pick_save(owner) {
        Ok(Some(path)) => write(shell, &path),
        Ok(None) => {}
        Err(error) => dialogs::message(
            shell,
            &format!("The file window could not be shown: {}", error.message()),
        ),
    }
}

fn write(shell: &Rc<Shell>, path: &Path) {
    let profile = match shell.form.to_profile() {
        Ok(profile) => profile,
        Err(error) => {
            dialogs::message(
                shell,
                &format!("The computer name could not be read: {}", error.message()),
            );
            return;
        }
    };
    match store::write_rdp(path, &profile) {
        Ok(()) => *shell.profile_path.borrow_mut() = Some(path.to_path_buf()),
        Err(error) => dialogs::message(shell, &format!("{} could not be saved: {error}", path.display())),
    }
}

pub(crate) fn open(shell: &Rc<Shell>) {
    let Some(owner) = shell.window_handle() else {
        return;
    };
    match pick_open(owner) {
        Ok(Some(path)) => load(shell, &path),
        Ok(None) => {}
        Err(error) => dialogs::message(
            shell,
            &format!("The file window could not be shown: {}", error.message()),
        ),
    }
}

fn load(shell: &Rc<Shell>, path: &Path) {
    let loaded = match store::read_rdp(path) {
        Ok(loaded) => loaded,
        Err(error) => {
            dialogs::message(shell, &format!("{} could not be opened: {error}", path.display()));
            return;
        }
    };
    shell.form.load(&loaded.profile);
    *shell.profile_path.borrow_mut() = Some(path.to_path_buf());
    shell.sync_dialog_from_form();
    shell.refresh_saved();

    let notes = notes(&loaded);
    if !notes.is_empty() {
        dialogs::message(shell, &notes.join("\n\n"));
    }
}

/// What the user should hear about a file that was read: lines that were skipped and settings that are not available here.
pub(crate) fn notes(loaded: &store::Loaded) -> Vec<String> {
    let mut notes = Vec::new();
    if loaded.skipped_lines > 0 {
        notes.push(format!(
            "{} lines could not be understood and were skipped.",
            loaded.skipped_lines
        ));
    }
    let ignored = loaded.profile.unsupported_requests();
    if !ignored.is_empty() {
        notes.push(format!(
            "This client does not support these settings from the file: {}.",
            ignored.join(", ")
        ));
    }
    notes
}
