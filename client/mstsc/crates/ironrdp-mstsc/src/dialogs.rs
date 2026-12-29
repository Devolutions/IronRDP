//! Message boxes and the small native Win32 modal windows opened from the connection dialog.

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::ptr;
use std::rc::Rc;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, DrawTextW, FillRect, GetSysColor, GetSysColorBrush, HBRUSH, HDC, HFONT, InvalidateRect,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::SystemServices::SS_LEFT;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TD_WARNING_ICON,
    TDCBF_CANCEL_BUTTON, TDCBF_OK_BUTTON, TDF_POSITION_RELATIVE_TO_WINDOW, TaskDialogIndirect,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetActiveWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX, BS_PUSHBUTTON, CB_SETITEMHEIGHT, CBN_SELCHANGE, CBS_DROPDOWNLIST,
    CBS_HASSTRINGS, CBS_OWNERDRAWFIXED, CreateWindowExW, DM_GETDEFID, DefWindowProcW, DestroyWindow, DispatchMessageW,
    ES_AUTOHSCROLL, GWLP_USERDATA, GetMessageW, GetNextDlgTabItem, GetWindowLongPtrW, IDOK, IDYES, IsChild,
    IsDialogMessageW, IsWindow, IsWindowVisible, KillTimer, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_YESNO,
    MESSAGEBOX_STYLE, MSG, MessageBoxW, PostQuitMessage, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
    SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_ACTIVATE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DPICHANGED, WM_DRAWITEM,
    WM_ERASEBKGND, WM_MEASUREITEM, WM_TIMER, WNDCLASS_STYLES, WS_CAPTION, WS_CLIPSIBLINGS, WS_EX_CLIENTEDGE,
    WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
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

const MODAL_STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0);
const MODAL_EX_STYLE: WINDOW_EX_STYLE = WS_EX_DLGMODALFRAME;

struct DipControl {
    hwnd: HWND,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    owner_draw_combo: bool,
}

struct DipTip {
    id: usize,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

struct ModalBuilder {
    window: HWND,
    dpi: u32,
    font: HFONT,
    tip: HWND,
    controls: Vec<DipControl>,
    tips: Vec<DipTip>,
}

impl ModalBuilder {
    #[expect(
        clippy::too_many_arguments,
        reason = "maps directly to Win32 control layout coordinates"
    )]
    fn control(
        &mut self,
        class: PCWSTR,
        text: &str,
        style: WINDOW_STYLE,
        ex_style: WINDOW_EX_STYLE,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        id: u16,
    ) -> windows_core::Result<HWND> {
        let hwnd = winui::create_control(
            self.window,
            class,
            text,
            style,
            ex_style,
            scale(x, self.dpi),
            scale(y, self.dpi),
            scale(w, self.dpi),
            scale(h, self.dpi),
            id,
            Some(self.font),
        )?;
        let owner_draw_combo = style.0 & winui::style(CBS_OWNERDRAWFIXED).0 != 0;
        self.controls.push(DipControl {
            hwnd,
            x,
            y,
            w,
            h,
            owner_draw_combo,
        });
        Ok(hwnd)
    }

    fn tip_rect(&mut self, id: usize, x: f64, y: f64, w: f64, h: f64, text: &str) {
        let px = scale(x, self.dpi);
        let py = scale(y, self.dpi);
        let pw = scale(w, self.dpi);
        let ph = scale(h, self.dpi);
        winui::tooltip_add_rect(
            self.tip,
            self.window,
            id,
            RECT {
                left: px,
                top: py,
                right: px + pw,
                bottom: py + ph,
            },
            text,
        );
        self.tips.push(DipTip { id, x, y, w, h });
    }
}

type OkHook = Box<dyn FnMut(HWND) -> bool>;
type CommandHook = Box<dyn FnMut(HWND, u16, u16)>;
type DrawItemHook = Box<dyn FnMut(&DRAWITEMSTRUCT, u32) -> bool>;
type TimerHook = Box<dyn FnMut(HWND)>;

struct ModalState {
    bg_brush: OwnedBrush,
    font: RefCell<OwnedFont>,
    dpi: Cell<u32>,
    tip: HWND,
    width_dip: f64,
    height_dip: f64,
    controls: Vec<DipControl>,
    tips: Vec<DipTip>,
    on_ok: RefCell<OkHook>,
    on_command: RefCell<CommandHook>,
    on_draw_item: RefCell<DrawItemHook>,
    on_timer: RefCell<TimerHook>,
    saved_focus: Cell<HWND>,
    closed: Cell<bool>,
}

impl ModalState {
    /// Updates item height for owner-drawn ComboBox controls when created or scaled to a new DPI.
    fn apply_owner_draw_combo_height(hwnd: HWND, dpi: u32) {
        let item_height = isize::try_from(scale(18.0, dpi)).unwrap_or(18);
        // SAFETY: `hwnd` is a live owner-draw ComboBox control; `-1` sets the selection box height and `0` sets list item height.
        unsafe {
            SendMessageW(
                hwnd,
                CB_SETITEMHEIGHT,
                Some(WPARAM(usize::MAX)),
                Some(LPARAM(item_height)),
            )
        };
        // SAFETY: `hwnd` is a live owner-draw ComboBox control.
        unsafe { SendMessageW(hwnd, CB_SETITEMHEIGHT, Some(WPARAM(0)), Some(LPARAM(item_height))) };
    }

    fn on_dpi_changed(&self, window: HWND, new_dpi: u32, suggested: Option<RECT>) {
        let dpi = new_dpi.max(96);
        self.dpi.set(dpi);
        let new_font = {
            let mut slot = self.font.borrow_mut();
            *slot = OwnedFont::new(dpi, 12.0, false);
            slot.handle()
        };
        let (win_w, win_h) = winui::adjust_window_size(
            scale(self.width_dip, dpi),
            scale(self.height_dip - 32.0, dpi),
            MODAL_STYLE,
            MODAL_EX_STYLE,
            dpi,
        );
        let (x, y) = suggested.map_or((0, 0), |rect| (rect.left, rect.top));
        let flags = if suggested.is_some() {
            SWP_NOZORDER | SWP_NOACTIVATE
        } else {
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE
        };
        // SAFETY: updates this modal's bounds for the new monitor DPI.
        let _ = unsafe { SetWindowPos(window, None, x, y, win_w, win_h, flags) };
        let _ = win::keep_icon(window);
        for control in &self.controls {
            winui::set_font(control.hwnd, new_font);
            winui::set_rect(
                control.hwnd,
                scale(control.x, dpi),
                scale(control.y, dpi),
                scale(control.w, dpi),
                scale(control.h, dpi),
            );
            if control.owner_draw_combo {
                Self::apply_owner_draw_combo_height(control.hwnd, dpi);
            }
        }
        for tip in &self.tips {
            let px = scale(tip.x, dpi);
            let py = scale(tip.y, dpi);
            let pw = scale(tip.w, dpi);
            let ph = scale(tip.h, dpi);
            winui::tooltip_update_rect(
                self.tip,
                window,
                tip.id,
                RECT {
                    left: px,
                    top: py,
                    right: px + pw,
                    bottom: py + ph,
                },
            );
        }
        // SAFETY: repaints the modal with the new DPI layout and font.
        let _ = unsafe { InvalidateRect(Some(window), None, true) };
    }
}

unsafe extern "system" fn modal_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Handle `WM_MEASUREITEM` even during `CreateWindowExW` before `GWLP_USERDATA` is attached.
    if message == WM_MEASUREITEM {
        let measure_ptr = ptr::with_exposed_provenance_mut::<MEASUREITEMSTRUCT>(lparam.0.cast_unsigned());
        if !measure_ptr.is_null() {
            let dpi = win::dpi_of(window).unwrap_or(96);
            // SAFETY: Windows passes a valid mutable `MEASUREITEMSTRUCT` pointer for `WM_MEASUREITEM`.
            unsafe { (*measure_ptr).itemHeight = u32::try_from(scale(18.0, dpi)).unwrap_or(18) };
            return LRESULT(1);
        }
    }
    // SAFETY: reads the user-data pointer owned by `run_modal` on the stack while the window is alive.
    let raw = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) };
    let state_ptr = ptr::with_exposed_provenance::<ModalState>(raw.cast_unsigned());
    if !state_ptr.is_null() {
        // SAFETY: `state_ptr` lives on `run_modal`'s stack for the entire lifetime of `window`.
        let state = unsafe { &*state_ptr };
        match message {
            DM_GETDEFID => {
                return winui::DEFAULT_OK_RESULT;
            }
            WM_ERASEBKGND => {
                let hdc = HDC(ptr::with_exposed_provenance_mut::<c_void>(wparam.0));
                if let Ok(rect) = win::client_rect(window) {
                    let brush = state.bg_brush.handle();
                    // SAFETY: `hdc` and `rect` are valid during `WM_ERASEBKGND`.
                    unsafe { FillRect(hdc, &rect, brush) };
                    return LRESULT(1);
                }
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let hdc = HDC(ptr::with_exposed_provenance_mut::<c_void>(wparam.0));
                // SAFETY: `hdc` is the paint DC provided by Windows.
                unsafe { SetBkMode(hdc, TRANSPARENT) };
                let brush = state.bg_brush.handle();
                return LRESULT(brush.0.expose_provenance().cast_signed());
            }
            WM_DPICHANGED => {
                let (new_dpi, suggested) = winui::decode_dpi_changed(wparam, lparam);
                state.on_dpi_changed(window, new_dpi, suggested);
                return LRESULT(0);
            }
            WM_DRAWITEM => {
                let item = ptr::with_exposed_provenance::<DRAWITEMSTRUCT>(lparam.0.cast_unsigned());
                if !item.is_null() {
                    // SAFETY: Windows passes a valid `DRAWITEMSTRUCT` pointer for `WM_DRAWITEM`.
                    let item_ref = unsafe { &*item };
                    let dpi = state.dpi.get();
                    if let Ok(mut draw_item) = state.on_draw_item.try_borrow_mut()
                        && (draw_item)(item_ref, dpi)
                    {
                        return LRESULT(1);
                    }
                }
            }
            WM_TIMER => {
                if let Ok(mut timer) = state.on_timer.try_borrow_mut() {
                    (timer)(window);
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = u16::try_from(wparam.0 & 0xFFFF).unwrap_or(0);
                let code = u16::try_from((wparam.0 >> 16) & 0xFFFF).unwrap_or(0);
                if id == winui::ID_OK && code == winui::NOTIFY_CLICKED {
                    let close = {
                        let Ok(mut on_ok) = state.on_ok.try_borrow_mut() else {
                            return LRESULT(0);
                        };
                        (on_ok)(window)
                    };
                    if close {
                        state.closed.set(true);
                    }
                    return LRESULT(0);
                }
                if id == winui::ID_CANCEL && code == winui::NOTIFY_CLICKED {
                    state.closed.set(true);
                    return LRESULT(0);
                }
                if let Ok(mut on_command) = state.on_command.try_borrow_mut() {
                    (on_command)(window, id, code);
                }
                return LRESULT(0);
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xFFFF) == 0 {
                    // SAFETY: querying current keyboard focus has no preconditions.
                    let focused = unsafe { GetFocus() };
                    // SAFETY: `window` is live; checking parent-child relation is safe.
                    if !focused.is_invalid() && unsafe { IsChild(window, focused) }.as_bool() {
                        state.saved_focus.set(focused);
                    }
                } else {
                    let saved = state.saved_focus.get();
                    // SAFETY: validates `saved` is a live, visible, enabled child of `window` before restoring focus.
                    let target = if !saved.is_invalid()
                        && unsafe { IsWindow(Some(saved)) }.as_bool()
                        && unsafe { IsChild(window, saved) }.as_bool()
                        && unsafe { IsWindowVisible(saved) }.as_bool()
                        && win::is_enabled(saved)
                    {
                        saved
                    } else {
                        // SAFETY: asks Windows for the first enabled tab-stop child of `window`.
                        unsafe { GetNextDlgTabItem(window, None, false) }.unwrap_or(window)
                    };
                    // SAFETY: `target` is a live window on this thread.
                    let _ = unsafe { SetFocus(Some(target)) };
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                state.closed.set(true);
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: forwards unmodified window messages to the default procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

struct ModalHooks {
    on_ok: OkHook,
    on_command: CommandHook,
    on_draw_item: DrawItemHook,
    on_timer: TimerHook,
    timer_ms: Option<u32>,
}

impl Default for ModalHooks {
    fn default() -> Self {
        Self {
            on_ok: Box::new(|_| true),
            on_command: Box::new(|_, _, _| {}),
            on_draw_item: Box::new(|_, _| false),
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
    build: impl FnOnce(&mut ModalBuilder) -> windows_core::Result<ModalHooks>,
) {
    let mut build = Some(build);
    run_modal_impl(shell, title, width_dip, height_dip, has_cancel, &mut |builder| {
        build.take().expect("modal builder runs once")(builder)
    });
}

fn run_modal_impl(
    shell: &Shell,
    title: &str,
    width_dip: f64,
    height_dip: f64,
    has_cancel: bool,
    build: &mut dyn FnMut(&mut ModalBuilder) -> windows_core::Result<ModalHooks>,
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
    let client_w = scale(width_dip, dpi);
    let client_h = scale(height_dip - 32.0, dpi);
    let (win_w, win_h) = winui::adjust_window_size(client_w, client_h, MODAL_STYLE, MODAL_EX_STYLE, dpi);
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
            MODAL_EX_STYLE,
            MODAL_CLASS,
            &title_wide,
            MODAL_STYLE,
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

    let mut builder = ModalBuilder {
        window,
        dpi,
        font: font.handle(),
        tip,
        controls: Vec::new(),
        tips: Vec::new(),
    };
    let hooks = match build(&mut builder) {
        Ok(hooks) => hooks,
        Err(error) => {
            // SAFETY: destroys the partially built modal window.
            let _ = unsafe { DestroyWindow(window) };
            message(shell, &format!("The window could not be created: {}", error.message()));
            return;
        }
    };

    let button_y_dip = height_dip - 66.0;
    let ok_x_dip = if has_cancel {
        width_dip - 174.0
    } else {
        width_dip - 90.0
    };
    let _ = builder.control(
        w!("BUTTON"),
        "OK",
        winui::style(BS_DEFPUSHBUTTON) | WS_TABSTOP | WS_VISIBLE,
        WINDOW_EX_STYLE::default(),
        ok_x_dip,
        button_y_dip,
        78.0,
        23.0,
        winui::ID_OK,
    );
    if has_cancel {
        let _ = builder.control(
            w!("BUTTON"),
            "Cancel",
            winui::style(BS_PUSHBUTTON) | WS_TABSTOP | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            width_dip - 90.0,
            button_y_dip,
            78.0,
            23.0,
            winui::ID_CANCEL,
        );
    }

    let timer_ms = hooks.timer_ms;
    let state = ModalState {
        bg_brush,
        font: RefCell::new(font),
        dpi: Cell::new(dpi),
        tip,
        width_dip,
        height_dip,
        controls: builder.controls,
        tips: builder.tips,
        on_ok: RefCell::new(hooks.on_ok),
        on_command: RefCell::new(hooks.on_command),
        on_draw_item: RefCell::new(hooks.on_draw_item),
        on_timer: RefCell::new(hooks.on_timer),
        saved_focus: Cell::new(HWND::default()),
        closed: Cell::new(false),
    };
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
    // SAFETY: locates the first visible, enabled tab-stop child so keyboard navigation works immediately.
    if let Ok(first) = unsafe { GetNextDlgTabItem(window, None, false) }
        && !first.is_invalid()
    {
        // SAFETY: focuses the initial tab-stop control of this live modal.
        let _ = unsafe { SetFocus(Some(first)) };
    }

    let mut msg = MSG::default();
    let mut quit_code: Option<i32> = None;
    while !state.closed.get() {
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
    // SAFETY: re-enables the owner before destroying the modal so Windows activates the owner instead of another app.
    let _ = unsafe { EnableWindow(owner, true) };
    // SAFETY: restores activation to the owner window before tearing down the modal.
    let _ = unsafe { SetActiveWindow(owner) };
    // SAFETY: destroys this modal window owned by the current thread.
    let _ = unsafe { DestroyWindow(window) };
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
    run_modal(shell, "About", 360.0, 200.0, false, |modal| {
        modal.control(
            w!("STATIC"),
            TITLE,
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            16.0,
            328.0,
            18.0,
            0,
        )?;
        modal.control(
            w!("STATIC"),
            &version,
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            38.0,
            328.0,
            18.0,
            0,
        )?;
        modal.control(
            w!("STATIC"),
            &body,
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            66.0,
            328.0,
            64.0,
            0,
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
    run_modal(shell, "Help", 400.0, 270.0, false, |modal| {
        for (paragraph, top) in PARAGRAPHS {
            modal.control(
                w!("STATIC"),
                paragraph,
                WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                16.0,
                top,
                368.0,
                44.0,
                0,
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
    run_modal(shell, "Connection information", 440.0, 300.0, false, |modal| {
        let initial = format_text();
        let label = modal.control(
            w!("STATIC"),
            &initial,
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            16.0,
            408.0,
            210.0,
            0,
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
    });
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

    run_modal(shell, "Remote Audio", 360.0, 220.0, true, |modal| {
        let combo = modal.control(
            w!("COMBOBOX"),
            "",
            winui::style(CBS_DROPDOWNLIST | CBS_HASSTRINGS | CBS_OWNERDRAWFIXED)
                | WS_VSCROLL
                | WS_TABSTOP
                | WS_CLIPSIBLINGS
                | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            34.0,
            328.0,
            120.0,
            ID_PLAYBACK,
        )?;
        winui::combo_fill(combo, &LABELS);
        winui::combo_set_sel(combo, initial_sel);
        ModalState::apply_owner_draw_combo_height(combo, modal.dpi);

        let recording = modal.control(
            w!("BUTTON"),
            "Record from this computer",
            winui::style(BS_AUTOCHECKBOX) | WS_TABSTOP | WS_CLIPSIBLINGS | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            106.0,
            320.0,
            20.0,
            201,
        )?;
        winui::set_checked(recording, initial_capture);

        modal.control(
            w!("BUTTON"),
            "Remote audio playback",
            winui::style(BS_GROUPBOX) | WS_CLIPSIBLINGS | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            8.0,
            10.0,
            344.0,
            66.0,
            0,
        )?;
        modal.control(
            w!("BUTTON"),
            "Remote audio recording",
            winui::style(BS_GROUPBOX) | WS_CLIPSIBLINGS | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            8.0,
            86.0,
            344.0,
            52.0,
            0,
        )?;

        let mut last_valid = initial_sel;
        Ok(ModalHooks {
            on_command: Box::new(move |_, id, code| {
                if id == ID_PLAYBACK && code == winui::u16_const(CBN_SELCHANGE) {
                    let sel = winui::combo_get_sel(combo);
                    // "Play on the remote computer" is disabled and cannot be chosen.
                    if sel == 2 {
                        winui::combo_set_sel(combo, last_valid);
                    } else if 0 <= sel {
                        last_valid = sel;
                    }
                }
            }),
            on_draw_item: Box::new(move |item, dpi| {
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

    run_modal(shell, "Local Devices and Resources", 360.0, 250.0, true, |modal| {
        modal.control(
            w!("STATIC"),
            "Share these with the remote session:",
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            12.0,
            328.0,
            18.0,
            0,
        )?;
        let mut make_check = |label: &str, top: f64, enabled: bool, id: u16| -> windows_core::Result<HWND> {
            let hwnd = modal.control(
                w!("BUTTON"),
                label,
                winui::style(BS_AUTOCHECKBOX) | WS_TABSTOP | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                24.0,
                top,
                312.0,
                20.0,
                id,
            )?;
            if !enabled {
                winui::set_enabled(hwnd, false);
                modal.tip_rect(usize::from(id), 24.0, top, 312.0, 20.0, UNSUPPORTED_TIP);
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
    });
}

pub(crate) fn gateway_settings(shell: &Rc<Shell>) {
    const ID_ENABLE: u16 = 400;
    const ID_HOST: u16 = 401;
    const ID_UNSUPPORTED: u16 = 402;

    let shell_ok = Rc::clone(shell);
    let init_enabled = shell.form.gateway_usage.get();
    let init_host = shell.form.gateway_host.borrow().clone();

    run_modal(shell, "Gateway Settings", 360.0, 200.0, true, |modal| {
        let enable = modal.control(
            w!("BUTTON"),
            "Use a gateway server",
            winui::style(BS_AUTOCHECKBOX) | WS_TABSTOP | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            14.0,
            328.0,
            20.0,
            ID_ENABLE,
        )?;
        winui::set_checked(enable, init_enabled);

        modal.control(
            w!("STATIC"),
            "Server name:",
            WINDOW_STYLE(SS_LEFT.0) | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            42.0,
            328.0,
            18.0,
            0,
        )?;
        let host = modal.control(
            w!("EDIT"),
            &init_host,
            winui::style(ES_AUTOHSCROLL) | WS_TABSTOP | WS_VISIBLE,
            WS_EX_CLIENTEDGE,
            16.0,
            62.0,
            328.0,
            22.0,
            ID_HOST,
        )?;
        winui::set_enabled(host, init_enabled);

        let unsupported = modal.control(
            w!("BUTTON"),
            "Use the gateway account for the remote computer",
            winui::style(BS_AUTOCHECKBOX) | WS_TABSTOP | WS_VISIBLE,
            WINDOW_EX_STYLE::default(),
            16.0,
            94.0,
            328.0,
            20.0,
            ID_UNSUPPORTED,
        )?;
        winui::set_enabled(unsupported, false);
        modal.tip_rect(usize::from(ID_UNSUPPORTED), 16.0, 94.0, 328.0, 20.0, UNSUPPORTED_TIP);

        Ok(ModalHooks {
            on_command: Box::new(move |_, id, code| {
                if id == ID_ENABLE && code == winui::NOTIFY_CLICKED {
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
    });
}
