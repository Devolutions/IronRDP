//! Opening and saving `.rdp` files from the dialog.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustolonia::{FileTypeFilter, OpenFilePickerOptions, PickerOutcome, SaveFilePickerOptions};

use crate::dialogs;
use crate::store;
use crate::ui::Shell;

fn rdp_files() -> FileTypeFilter {
    FileTypeFilter::new("RDP Files (*.rdp)").with_extension("rdp")
}

fn chosen(outcome: &PickerOutcome) -> Result<Option<PathBuf>, &'static str> {
    let Some(item) = outcome.items().first() else {
        return Ok(None);
    };
    item.local_path()
        .map(|path| Some(path.to_path_buf()))
        .ok_or("The selected file is not on a local drive.")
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
        .map_err(|error| format!("The computer name could not be read: {error}"))
        .and_then(|profile| {
            store::write_default(path, &profile)
                .map_err(|error| format!("{} could not be saved: {error}", path.display()))
        });
    if let Err(message) = written {
        dialogs::message(shell, &message);
    }
}

pub(crate) fn save_as(shell: &Rc<Shell>) {
    let Some(window) = shell.window.get() else {
        return;
    };
    let options = SaveFilePickerOptions::new()
        .title("Save As")
        .suggested_file_name("Default.rdp")
        .default_extension("rdp")
        .file_type(rdp_files());
    let task = Rc::clone(shell);
    let started = shell.scope.spawn_local(async move {
        let outcome = task.scope.save_file_on(&window, &options).await;
        match outcome.as_ref().map(chosen) {
            Ok(Ok(Some(path))) => write(&task, &path),
            Ok(Ok(None)) => {}
            Ok(Err(reason)) => dialogs::message(&task, reason),
            Err(error) => dialogs::message(&task, &format!("The file window could not be shown: {error}")),
        }
    });
    if let Err(error) = started {
        dialogs::message(shell, &format!("The file window could not be shown: {error}"));
    }
}

fn write(shell: &Rc<Shell>, path: &Path) {
    let profile = match shell.form.to_profile() {
        Ok(profile) => profile,
        Err(error) => {
            dialogs::message(shell, &format!("The computer name could not be read: {error}"));
            return;
        }
    };
    match store::write_rdp(path, &profile) {
        Ok(()) => *shell.profile_path.borrow_mut() = Some(path.to_path_buf()),
        Err(error) => dialogs::message(shell, &format!("{} could not be saved: {error}", path.display())),
    }
}

pub(crate) fn open(shell: &Rc<Shell>) {
    let Some(window) = shell.window.get() else {
        return;
    };
    let options = OpenFilePickerOptions::new().title("Open").file_type(rdp_files());
    let task = Rc::clone(shell);
    let started = shell.scope.spawn_local(async move {
        let outcome = task.scope.open_files_on(&window, &options).await;
        match outcome.as_ref().map(chosen) {
            Ok(Ok(Some(path))) => load(&task, &path),
            Ok(Ok(None)) => {}
            Ok(Err(reason)) => dialogs::message(&task, reason),
            Err(error) => dialogs::message(&task, &format!("The file window could not be shown: {error}")),
        }
    });
    if let Err(error) = started {
        dialogs::message(shell, &format!("The file window could not be shown: {error}"));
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
