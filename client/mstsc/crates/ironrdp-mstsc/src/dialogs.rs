//! Message boxes and the small native Win32 modal windows opened from the connection dialog.

use core::cell::RefCell;
use core::ffi::c_void;
use core::ptr;
use std::rc::Rc;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, DrawTextW, FillRect, GetSysColor, GetSysColorBrush, HBRUSH, HDC, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::SystemServices::SS_LEFT;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ODS_SELECTED, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TD_WARNING_ICON, TDCBF_CANCEL_BUTTON,
    TDCBF_OK_BUTTON, TDF_POSITION_RELATIVE_TO_WINDOW, TaskDialogIndirect,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetActiveWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX, BS_PUSHBUTTON, CBN_SELCHANGE, CBS_DROPDOWNLIST,
    CBS_HASSTRINGS, CBS_OWNERDRAWFIXED, CreateWindowExW, DC_HASDEFID, DM_GETDEFID, DefWindowProcW, DestroyWindow,
    DispatchMessageW, ES_AUTOHSCROLL, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, IDCANCEL, IDOK, IDYES,
    IsDialogMessageW, KillTimer, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_YESNO, MESSAGEBOX_STYLE, MSG, MessageBoxW,
    PostQuitMessage, SW_SHOW, SetTimer, SetWindowLongPtrW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DRAWITEM, WM_ERASEBKGND, WM_TIMER, WNDCLASS_STYLES,
    WS_CAPTION, WS_CLIPSIBLINGS, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    WS_VSCROLL,
};
use windows_core::{BOOL, HSTRING, PCWSTR, w};

use crate::dialog::UNSUPPORTED_TIP;
use crate::profile::{AudioPlayback, is_valid_server_name};
use crate::ui::{Mode, Shell, TITLE};
use crate::win;
use crate::winui::{self, OwnedBrush, OwnedFont, scale};

const MODAL_CLASS: PCWSTR = w!("IronRdpMstscModal");
const INFO_TIMER_ID: usize = 100;

fn show(shell: &Shell, content: &str, style: MESSAGEBOX_STYLE) -> bool {
    show_over(shell.window_handle().unwrap_or_default(), content, style)
}

fn show_over(owner: HWND, content: &str, style: MESSAGEBOX_STYLE) -> bool {
    let content = HSTRING::from(content);
    let title = HSTRING::from(TITLE);
    // SAFETY: both strings outlive the call, and `owner` is a live window or null.
    let answer = unsafe { MessageBoxW(Some(owner), &content, &title, style) };
    answer == IDYES
}

/// Tells the user about a failure or a fact they need to act on.
pub(crate) fn message(shell: &Shell, content: &str) {
    show(shell, content, MB_OK | MB_ICONERROR);
}

/// Asks a yes or no question.
pub(crate) fn confirm(shell: &Shell, content: &str) -> bool {
    show(shell, content, MB_YESNO | MB_ICONQUESTION)
}

/// What the user chose when asked to end the session.
pub(crate) struct EndChoice {
    pub(crate) end: bool,
    pub(crate) stop_asking: bool,
}

/// Asks whether to end the session with `address`, with a box that turns the question off.
///
/// Where the task dialog cannot be shown, a plain yes or no question is asked, which has no such box.
pub(crate) fn confirm_end_session(shell: &Shell, address: &str) -> EndChoice {
    let title = HSTRING::from(TITLE);
    let instruction = HSTRING::from("End this remote session?");
    let content = HSTRING::from(format!(
        "Closing the window disconnects you from {address}. Programs that are running there stay open."
    ));
    let verification = HSTRING::from("Don't ask me again");
    let config = TASKDIALOGCONFIG {
        cbSize: u32::try_from(size_of::<TASKDIALOGCONFIG>()).unwrap_or_default(),
        hwndParent: shell.window_handle().unwrap_or_default(),
        dwFlags: TDF_POSITION_RELATIVE_TO_WINDOW,
        dwCommonButtons: TDCBF_OK_BUTTON | TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_WARNING_ICON,
        },
        pszMainInstruction: PCWSTR(instruction.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        nDefaultButton: IDOK.0,
        pszVerificationText: PCWSTR(verification.as_ptr()),
        ..TASKDIALOGCONFIG::default()
    };
    let mut button = 0;
    let mut checked = BOOL::default();
    // SAFETY: the configuration and every string it points to outlive the call, and both outputs are live locals.
    let shown = unsafe { TaskDialogIndirect(&config, Some(&mut button), None, Some(&mut checked)) };
    match shown {
        Ok(()) => EndChoice {
            end: button == IDOK.0,
            stop_asking: checked.as_bool(),
        },
        Err(_) => EndChoice {
            end: confirm(shell, &format!("End the session with {address}?")),
            stop_asking: false,
        },
    }
}

struct ModalState {
    bg_brush: OwnedBrush,
    _font: OwnedFont,
    on_ok: Box<dyn FnMut(HWND) -> bool>,
    on_command: Box<dyn FnMut(HWND, u16, u16)>,
    on_draw_item: Box<dyn FnMut(&DRAWITEMSTRUCT) -> bool>,
    on_timer: Box<dyn FnMut(HWND)>,
    closed: bool,
}

unsafe extern "system" fn modal_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: reads the user-data pointer owned by `run_modal` on the stack while the window is alive.
    let raw = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) };
    let state_ptr = ptr::with_exposed_provenance_mut::<RefCell<ModalState>>(raw.cast_unsigned());
    if !state_ptr.is_null() {
        // SAFETY: `state_ptr` lives on `run_modal`'s stack for the entire lifetime of `window`.
        let cell = unsafe { &*state_ptr };
        match message {
            DM_GETDEFID => {
                let value = (usize::try_from(DC_HASDEFID).unwrap_or(0) << 16) | usize::try_from(IDOK.0).unwrap_or(1);
                return LRESULT(value.cast_signed());
            }
            WM_ERASEBKGND => {
                let hdc = HDC(ptr::with_exposed_provenance_mut::<c_void>(wparam.0));
                if let Ok(rect) = win::client_rect(window) {
                    let brush = cell.borrow().bg_brush.handle();
                    // SAFETY: `hdc` and `rect` are valid during `WM_ERASEBKGND`.
                    unsafe { FillRect(hdc, &rect, brush) };
                    return LRESULT(1);
                }
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let hdc = HDC(ptr::with_exposed_provenance_mut::<c_void>(wparam.0));
                // SAFETY: `hdc` is the paint DC provided by Windows.
                unsafe { SetBkMode(hdc, TRANSPARENT) };
                let brush = cell.borrow().bg_brush.handle();
                return LRESULT(brush.0.expose_provenance().cast_signed());
            }
            WM_DRAWITEM => {
                let item = ptr::with_exposed_provenance::<DRAWITEMSTRUCT>(lparam.0.cast_unsigned());
                if !item.is_null() {
                    // SAFETY: Windows passes a valid `DRAWITEMSTRUCT` pointer for `WM_DRAWITEM`.
                    let item_ref = unsafe { &*item };
                    if let Ok(mut state) = cell.try_borrow_mut()
                        && (state.on_draw_item)(item_ref)
                    {
                        return LRESULT(1);
                    }
                }
            }
            WM_TIMER => {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    (state.on_timer)(window);
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = u16::try_from(wparam.0 & 0xFFFF).unwrap_or(0);
                let code = u16::try_from((wparam.0 >> 16) & 0xFFFF).unwrap_or(0);
                if id == u16::try_from(IDOK.0).unwrap_or(1) && code == u16::try_from(BN_CLICKED).unwrap_or(0) {
                    let close = {
                        let Ok(mut state) = cell.try_borrow_mut() else {
                            return LRESULT(0);
                        };
                        (state.on_ok)(window)
                    };
                    if close {
                        cell.borrow_mut().closed = true;
                        // SAFETY: destroys this modal window owned by the current thread.
                        let _ = unsafe { DestroyWindow(window) };
                    }
                    return LRESULT(0);
                }
                if id == u16::try_from(IDCANCEL.0).unwrap_or(2) && code == u16::try_from(BN_CLICKED).unwrap_or(0) {
                    cell.borrow_mut().closed = true;
                    // SAFETY: destroys this modal window owned by the current thread.
                    let _ = unsafe { DestroyWindow(window) };
                    return LRESULT(0);
                }
                if let Ok(mut state) = cell.try_borrow_mut() {
                    (state.on_command)(window, id, code);
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                cell.borrow_mut().closed = true;
                // SAFETY: destroys this modal window owned by the current thread.
                let _ = unsafe { DestroyWindow(window) };
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: forwards unmodified window messages to the default procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

struct ModalHooks {
    on_ok: Box<dyn FnMut(HWND) -> bool>,
    on_command: Box<dyn FnMut(HWND, u16, u16)>,
    on_draw_item: Box<dyn FnMut(&DRAWITEMSTRUCT) -> bool>,
    on_timer: Box<dyn FnMut(HWND)>,
    timer_ms: Option<u32>,
}

impl Default for ModalHooks {
    fn default() -> Self {
        Self {
            on_ok: Box::new(|_| true),
            on_command: Box::new(|_, _, _| {}),
            on_draw_item: Box::new(|_| false),
            on_timer: Box::new(|_| {}),
            timer_ms: None,
        }
    }
}

fn run_modal(
    shell: &Shell,
    title: &str,
    width_dip: f64,
    height_dip: f64,
    has_cancel: bool,
    build: impl FnOnce(HWND, u32, windows::Win32::Graphics::Gdi::HFONT, HWND) -> windows_core::Result<ModalHooks>,
) {
    let Some(owner) = shell.window_handle() else {
        return;
    };
    let bg_brush = OwnedBrush::solid(winui::DIALOG_BG);
    if let Err(error) = winui::register_class(
        MODAL_CLASS,
        Some(modal_proc),
        WNDCLASS_STYLES::default(),
        HBRUSH::default(),
    ) {
        message(
            shell,
            &format!("The window could not be registered: {}", error.message()),
        );
        return;
    }
    let dpi = win::dpi_of(owner).unwrap_or(96);
    let font = OwnedFont::new(dpi, 12.0, false);
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let ex_style = WS_EX_DLGMODALFRAME;
    let client_w = scale(width_dip, dpi);
    let client_h = scale(height_dip - 32.0, dpi);
    let (win_w, win_h) = winui::adjust_window_size(client_w, client_h, style, ex_style, dpi);
    let (x, y) = winui::center_on(owner, win_w, win_h);
    let module = match winui::instance() {
        Ok(module) => module,
        Err(error) => {
            message(shell, &format!("The window could not be created: {}", error.message()));
            return;
        }
    };
    let title_wide = HSTRING::from(title);
    // SAFETY: `MODAL_CLASS` is registered and `owner` is a live window on this thread.
    let window = match unsafe {
        CreateWindowExW(
            ex_style,
            MODAL_CLASS,
            &title_wide,
            style,
            x,
            y,
            win_w,
            win_h,
            Some(owner),
            None,
            Some(module),
            None,
        )
    } {
        Ok(window) => window,
        Err(error) => {
            message(shell, &format!("The window could not be created: {}", error.message()));
            return;
        }
    };
    let _ = win::keep_icon(window);
    let tip = winui::create_tooltip(window).unwrap_or_default();

    let hooks = match build(window, dpi, font.handle(), tip) {
        Ok(hooks) => hooks,
        Err(error) => {
            // SAFETY: destroys the partially built modal window.
            let _ = unsafe { DestroyWindow(window) };
            message(shell, &format!("The window could not be created: {}", error.message()));
            return;
        }
    };

    let button_y = scale(height_dip - 66.0, dpi);
    let button_w = scale(78.0, dpi);
    let button_h = scale(23.0, dpi);
    let ok_x = scale(
        if has_cancel {
            width_dip - 174.0
        } else {
            width_dip - 90.0
        },
        dpi,
    );
    let ok_id = u16::try_from(IDOK.0).unwrap_or(1);
    let _ = winui::create_control(
        window,
        w!("BUTTON"),
        "OK",
        WINDOW_STYLE(u32::try_from(BS_DEFPUSHBUTTON).unwrap_or(1)) | WS_TABSTOP | WS_VISIBLE,
        WINDOW_EX_STYLE::default(),
        ok_x,
        button_y,
        button_w,
        button_h,
        ok_id,
        Some(font.handle()),
    );
    if has_cancel {
        let cancel_id = u16::try_from(IDCANCEL.0).unwrap_or(2);
        let _ = winui::create_control(
            window,
            w!("BUTTON"),
            "Cancel",
            WINDOW_STYLE(u32::try_from(BS_PUSHBUTTON).unwrap_or(0)) | WS_TABSTOP | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            scale(width_dip - 90.0, dpi),
            button_y,
            button_w,
            button_h,
            cancel_id,
            Some(font.handle()),
        );
    }

    let timer_ms = hooks.timer_ms;
    let state = RefCell::new(ModalState {
        bg_brush,
        _font: font,
        on_ok: hooks.on_ok,
        on_command: hooks.on_command,
        on_draw_item: hooks.on_draw_item,
        on_timer: hooks.on_timer,
        closed: false,
    });
    let ptr_val = ptr::from_ref(&state).expose_provenance().cast_signed();
    // SAFETY: `state` outlives `window` because we clear user-data and destroy `window` before returning.
    unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, ptr_val) };

    if let Some(ms) = timer_ms {
        // SAFETY: `window` is live on this thread.
        unsafe { SetTimer(Some(window), INFO_TIMER_ID, ms, None) };
    }

    // SAFETY: disabling `owner` makes `window` truly modal.
    let _ = unsafe { EnableWindow(owner, false) };
    // SAFETY: shows the modal window on screen.
    let _ = unsafe { ShowWindow(window, SW_SHOW) };

    let mut msg = MSG::default();
    let mut quit_code: Option<i32> = None;
    while !state.borrow().closed {
        // SAFETY: standard thread message pump.
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if status <= 0 {
            if status == 0 {
                quit_code = Some(i32::try_from(msg.wParam.0).unwrap_or(0));
            }
            break;
        }
        // SAFETY: routes Tab, Enter, Escape and mnemonics for the modal dialog.
        if unsafe { IsDialogMessageW(window, &msg) }.as_bool() {
            continue;
        }
        // SAFETY: standard message translation.
        let _ = unsafe { TranslateMessage(&msg) };
        // SAFETY: standard message dispatch.
        unsafe { DispatchMessageW(&msg) };
    }

    if timer_ms.is_some() {
        // SAFETY: stops the timer if still active.
        let _ = unsafe { KillTimer(Some(window), INFO_TIMER_ID) };
    }
    // SAFETY: clears user-data before `state` drops.
    unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, 0) };
    if !state.borrow().closed {
        // SAFETY: ensures the modal window is destroyed if the loop exited early.
        let _ = unsafe { DestroyWindow(window) };
    }
    // SAFETY: re-enables the owner window.
    let _ = unsafe { EnableWindow(owner, true) };
    // SAFETY: restores activation to the owner window.
    let _ = unsafe { SetActiveWindow(owner) };
    if let Some(code) = quit_code {
        // Re-post any quit message so the outer message loop exits cleanly.
        // SAFETY: re-posts the application quit code to the thread queue.
        unsafe { PostQuitMessage(code) };
    }
}

pub(crate) fn about(shell: &Rc<Shell>) {
    let version = format!("Version {}", env!("CARGO_PKG_VERSION"));
    let body = format!(
        "A Windows-only connection client. The remote session is drawn by an ActiveX control hosted inside \
         this window. Next connection: {}.",
        shell.engine.get().label()
    );
    run_modal(shell, "About", 360.0, 200.0, false, |window, dpi, font, _| {
        winui::create_control(
            window,
            w!("STATIC"),
            TITLE,
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            scale(16.0, dpi),
            scale(16.0, dpi),
            scale(328.0, dpi),
            scale(18.0, dpi),
            0,
            Some(font),
        )?;
        winui::create_control(
            window,
            w!("STATIC"),
            &version,
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            scale(16.0, dpi),
            scale(38.0, dpi),
            scale(328.0, dpi),
            scale(18.0, dpi),
            0,
            Some(font),
        )?;
        winui::create_control(
            window,
            w!("STATIC"),
            &body,
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            scale(16.0, dpi),
            scale(66.0, dpi),
            scale(328.0, dpi),
            scale(64.0, dpi),
            0,
            Some(font),
        )?;
        Ok(ModalHooks::default())
    });
}

pub(crate) fn help(shell: &Rc<Shell>) {
    const PARAGRAPHS: [(&str, f64); 4] = [
        (
            "Type the name or address of a computer and choose Connect. You are asked for an account and a \
             password when the connection starts.",
            14.0,
        ),
        (
            "Show Options reveals the settings. Save and Save As write them to an .rdp file, and Open reads one \
             back.",
            62.0,
        ),
        (
            "Settings the remote desktop control cannot honour are shown dimmed, and a file that asks for one \
             is reported when it is opened.",
            110.0,
        ),
        (
            "Keys: F1 help, Ctrl+Tab and Ctrl+Shift+Tab switch tabs. The system menu chooses the IronRDP control or \
             the Windows mstscax.dll for the next connection.",
            158.0,
        ),
    ];
    run_modal(shell, "Help", 400.0, 270.0, false, |window, dpi, font, _| {
        for (paragraph, top) in PARAGRAPHS {
            winui::create_control(
                window,
                w!("STATIC"),
                paragraph,
                WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                scale(16.0, dpi),
                scale(top, dpi),
                scale(368.0, dpi),
                scale(44.0, dpi),
                0,
                Some(font),
            )?;
        }
        Ok(ModalHooks::default())
    });
}

pub(crate) fn connection_info(shell: &Rc<Shell>, details: String) {
    let format_text = {
        let shell = Rc::clone(shell);
        move || {
            if shell.mode.get() != Mode::Session {
                return String::from("This session has ended.");
            }
            let measurements = shell.network.get().map_or_else(
                || String::from("Network measurements have not been reported."),
                |status| status.description(),
            );
            format!("{details}\n\nLast reported network status:\n{measurements}")
        }
    };
    run_modal(
        shell,
        "Connection information",
        440.0,
        300.0,
        false,
        |window, dpi, font, _| {
            let initial = format_text();
            let label = winui::create_control(
                window,
                w!("STATIC"),
                &initial,
                WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                scale(16.0, dpi),
                scale(16.0, dpi),
                scale(408.0, dpi),
                scale(210.0, dpi),
                0,
                Some(font),
            )?;
            let mut last = initial;
            Ok(ModalHooks {
                on_timer: Box::new(move |_| {
                    let current = format_text();
                    if current != last {
                        winui::set_text(label, &current);
                        last = current;
                    }
                }),
                timer_ms: Some(250),
                ..ModalHooks::default()
            })
        },
    );
}

pub(crate) fn audio_settings(shell: &Rc<Shell>) {
    const ORDER: [AudioPlayback; 3] = [AudioPlayback::Local, AudioPlayback::Off, AudioPlayback::Remote];
    const LABELS: [&str; 3] = ["Play on this computer", "Do not play", "Play on the remote computer"];
    const ID_PLAYBACK: u16 = 200;

    let initial_sel = ORDER
        .iter()
        .position(|&mode| mode == shell.form.audio_playback.get())
        .and_then(|pos| i32::try_from(pos).ok())
        .unwrap_or(0);
    let initial_capture = shell.form.audio_capture.get();
    let shell_ok = Rc::clone(shell);

    run_modal(shell, "Remote Audio", 360.0, 220.0, true, |window, dpi, font, _| {
        let combo = winui::create_control(
            window,
            w!("COMBOBOX"),
            "",
            WINDOW_STYLE(u32::try_from(CBS_DROPDOWNLIST | CBS_HASSTRINGS | CBS_OWNERDRAWFIXED).unwrap_or(0))
                | WS_VSCROLL
                | WS_TABSTOP
                | WS_CLIPSIBLINGS
                | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            scale(16.0, dpi),
            scale(34.0, dpi),
            scale(328.0, dpi),
            scale(120.0, dpi),
            ID_PLAYBACK,
            Some(font),
        )?;
        winui::combo_fill_str(combo, &LABELS);
        winui::combo_set_sel(combo, initial_sel);

        let recording = winui::create_control(
            window,
            w!("BUTTON"),
            "Record from this computer",
            WINDOW_STYLE(u32::try_from(BS_AUTOCHECKBOX).unwrap_or(3)) | WS_TABSTOP | WS_CLIPSIBLINGS | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            scale(16.0, dpi),
            scale(106.0, dpi),
            scale(320.0, dpi),
            scale(20.0, dpi),
            201,
            Some(font),
        )?;
        winui::set_checked(recording, initial_capture);

        winui::create_control(
            window,
            w!("BUTTON"),
            "Remote audio playback",
            WINDOW_STYLE(u32::try_from(BS_GROUPBOX).unwrap_or(7)) | WS_CLIPSIBLINGS | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            scale(8.0, dpi),
            scale(10.0, dpi),
            scale(344.0, dpi),
            scale(66.0, dpi),
            0,
            Some(font),
        )?;
        winui::create_control(
            window,
            w!("BUTTON"),
            "Remote audio recording",
            WINDOW_STYLE(u32::try_from(BS_GROUPBOX).unwrap_or(7)) | WS_CLIPSIBLINGS | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            scale(8.0, dpi),
            scale(86.0, dpi),
            scale(344.0, dpi),
            scale(52.0, dpi),
            0,
            Some(font),
        )?;

        let mut last_valid = initial_sel;
        Ok(ModalHooks {
            on_command: Box::new(move |_, id, code| {
                if id == ID_PLAYBACK && code == u16::try_from(CBN_SELCHANGE).unwrap_or(1) {
                    let sel = winui::combo_get_sel(combo);
                    // "Play on the remote computer" is disabled and cannot be chosen.
                    if sel == 2 {
                        winui::combo_set_sel(combo, last_valid);
                    } else if sel >= 0 {
                        last_valid = sel;
                    }
                }
            }),
            on_draw_item: Box::new(move |item| {
                if item.CtlID != u32::from(ID_PLAYBACK) {
                    return false;
                }
                let index = usize::try_from(item.itemID).unwrap_or(usize::MAX);
                let Some(&label) = LABELS.get(index) else {
                    return false;
                };
                let disabled = index == 2;
                let selected = !disabled && (item.itemState.0 & ODS_SELECTED.0 != 0);
                let bg = if selected { COLOR_HIGHLIGHT } else { COLOR_WINDOW };
                let fg = if disabled {
                    COLOR_GRAYTEXT
                } else if selected {
                    COLOR_HIGHLIGHTTEXT
                } else {
                    COLOR_WINDOWTEXT
                };
                // SAFETY: `bg` is a valid system color index.
                let brush = HBRUSH(unsafe { GetSysColorBrush(bg) }.0);
                // SAFETY: `item.hDC` and `item.rcItem` are valid during `WM_DRAWITEM`.
                unsafe { FillRect(item.hDC, &item.rcItem, brush) };
                // SAFETY: `fg` is a valid system color index.
                let color = COLORREF(unsafe { GetSysColor(fg) });
                // SAFETY: `item.hDC` is valid.
                unsafe { SetBkMode(item.hDC, TRANSPARENT) };
                // SAFETY: `item.hDC` is valid.
                unsafe { SetTextColor(item.hDC, color) };
                let mut text_rect = item.rcItem;
                text_rect.left += scale(4.0, dpi);
                let mut wide: Vec<u16> = label.encode_utf16().collect();
                // SAFETY: `item.hDC`, `wide`, and `text_rect` are valid.
                unsafe {
                    DrawTextW(
                        item.hDC,
                        &mut wide,
                        &mut text_rect,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                }
                true
            }),
            on_ok: Box::new(move |_| {
                let sel = usize::try_from(winui::combo_get_sel(combo)).unwrap_or(0);
                if let Some(&mode) = ORDER.get(sel) {
                    shell_ok.form.audio_playback.set(mode);
                }
                shell_ok.form.audio_capture.set(winui::is_checked(recording));
                true
            }),
            ..ModalHooks::default()
        })
    });
}

pub(crate) fn more_devices(shell: &Rc<Shell>) {
    let shell_ok = Rc::clone(shell);
    let init_smart = shell.form.redirect_smart_cards.get();
    let init_ports = shell.form.redirect_ports.get();
    let init_drives = shell.form.redirect_drives.get();

    run_modal(
        shell,
        "Local Devices and Resources",
        360.0,
        250.0,
        true,
        |window, dpi, font, tip| {
            winui::create_control(
                window,
                w!("STATIC"),
                "Share these with the remote session:",
                WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                scale(16.0, dpi),
                scale(12.0, dpi),
                scale(328.0, dpi),
                scale(18.0, dpi),
                0,
                Some(font),
            )?;
            let make_check = |label: &str, top: f64, enabled: bool, id: u16| -> windows_core::Result<HWND> {
                let x = scale(24.0, dpi);
                let y = scale(top, dpi);
                let w = scale(312.0, dpi);
                let h = scale(20.0, dpi);
                let hwnd = winui::create_control(
                    window,
                    w!("BUTTON"),
                    label,
                    WINDOW_STYLE(u32::try_from(BS_AUTOCHECKBOX).unwrap_or(3)) | WS_TABSTOP | WS_VISIBLE,
                    WINDOW_EX_STYLE::default(),
                    x,
                    y,
                    w,
                    h,
                    id,
                    Some(font),
                )?;
                if !enabled {
                    winui::set_enabled(hwnd, false);
                    winui::tooltip_add_rect(
                        tip,
                        window,
                        usize::from(id),
                        RECT {
                            left: x,
                            top: y,
                            right: x + w,
                            bottom: y + h,
                        },
                        UNSUPPORTED_TIP,
                    );
                }
                Ok(hwnd)
            };
            let smart_cards = make_check("Smart cards", 38.0, true, 300)?;
            let ports = make_check("Ports", 62.0, true, 301)?;
            let drives = make_check("Drives", 86.0, true, 302)?;
            let _ = make_check("Video capture devices", 110.0, false, 303)?;
            let _ = make_check("Other plug and play devices", 134.0, false, 304)?;

            winui::set_checked(smart_cards, init_smart);
            winui::set_checked(ports, init_ports);
            winui::set_checked(drives, init_drives);

            Ok(ModalHooks {
                on_ok: Box::new(move |_| {
                    shell_ok.form.redirect_smart_cards.set(winui::is_checked(smart_cards));
                    shell_ok.form.redirect_ports.set(winui::is_checked(ports));
                    shell_ok.form.redirect_drives.set(winui::is_checked(drives));
                    true
                }),
                ..ModalHooks::default()
            })
        },
    );
}

pub(crate) fn gateway_settings(shell: &Rc<Shell>) {
    const ID_ENABLE: u16 = 400;
    const ID_HOST: u16 = 401;
    const ID_UNSUPPORTED: u16 = 402;

    let shell_ok = Rc::clone(shell);
    let init_enabled = shell.form.gateway_usage.get();
    let init_host = shell.form.gateway_host.borrow().clone();

    run_modal(
        shell,
        "Gateway Settings",
        360.0,
        200.0,
        true,
        |window, dpi, font, tip| {
            let enable = winui::create_control(
                window,
                w!("BUTTON"),
                "Use a gateway server",
                WINDOW_STYLE(u32::try_from(BS_AUTOCHECKBOX).unwrap_or(3)) | WS_TABSTOP | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                scale(16.0, dpi),
                scale(14.0, dpi),
                scale(328.0, dpi),
                scale(20.0, dpi),
                ID_ENABLE,
                Some(font),
            )?;
            winui::set_checked(enable, init_enabled);

            winui::create_control(
                window,
                w!("STATIC"),
                "Server name:",
                WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                scale(16.0, dpi),
                scale(42.0, dpi),
                scale(328.0, dpi),
                scale(18.0, dpi),
                0,
                Some(font),
            )?;
            let host = winui::create_control(
                window,
                w!("EDIT"),
                &init_host,
                WINDOW_STYLE(u32::try_from(ES_AUTOHSCROLL).unwrap_or(0)) | WS_TABSTOP | WS_VISIBLE,
                WS_EX_CLIENTEDGE,
                scale(16.0, dpi),
                scale(62.0, dpi),
                scale(328.0, dpi),
                scale(22.0, dpi),
                ID_HOST,
                Some(font),
            )?;
            winui::set_enabled(host, init_enabled);

            let ux = scale(16.0, dpi);
            let uy = scale(94.0, dpi);
            let uw = scale(328.0, dpi);
            let uh = scale(20.0, dpi);
            let unsupported = winui::create_control(
                window,
                w!("BUTTON"),
                "Use the gateway account for the remote computer",
                WINDOW_STYLE(u32::try_from(BS_AUTOCHECKBOX).unwrap_or(3)) | WS_TABSTOP | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                ux,
                uy,
                uw,
                uh,
                ID_UNSUPPORTED,
                Some(font),
            )?;
            winui::set_enabled(unsupported, false);
            winui::tooltip_add_rect(
                tip,
                window,
                usize::from(ID_UNSUPPORTED),
                RECT {
                    left: ux,
                    top: uy,
                    right: ux + uw,
                    bottom: uy + uh,
                },
                UNSUPPORTED_TIP,
            );

            Ok(ModalHooks {
                on_command: Box::new(move |_, id, code| {
                    if id == ID_ENABLE && code == u16::try_from(BN_CLICKED).unwrap_or(0) {
                        winui::set_enabled(host, winui::is_checked(enable));
                    }
                }),
                on_ok: Box::new(move |modal_hwnd| {
                    let enabled = winui::is_checked(enable);
                    let name = winui::get_text(host).unwrap_or_default().trim().to_owned();
                    if enabled && !is_valid_server_name(&name) {
                        show_over(
                            modal_hwnd,
                            "Type the name or address of the gateway server.",
                            MB_OK | MB_ICONERROR,
                        );
                        winui::set_text(host, &name);
                        // SAFETY: `host` is a live edit control belonging to this modal.
                        let _ = unsafe { SetFocus(Some(host)) };
                        return false;
                    }
                    shell_ok.form.gateway_usage.set(enabled);
                    *shell_ok.form.gateway_host.borrow_mut() = name;
                    true
                }),
                ..ModalHooks::default()
            })
        },
    );
}
