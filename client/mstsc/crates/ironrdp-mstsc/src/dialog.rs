//! The native Win32 connection dialog: the banner, the collapsed form, and the five option tabs.
//!
//! Each option tab is hosted inside its own `WS_EX_CONTROLPARENT` child page window sized to the `SysTabControl32`
//! display rectangle so switching tabs paints cleanly with zero bleed-through and group boxes never clip inner controls.

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DrawFocusRect, DrawTextW, FillRect, HBRUSH, HFONT, InvalidateRect,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::SystemServices::{SS_CENTER, SS_LEFT, SS_OWNERDRAW};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, LWS_TRANSPARENT, ODS_FOCUS, ODS_SELECTED, TBS_AUTOTICKS, TBS_BOTTOM, TBS_HORZ, TCS_TABS, WC_LINK,
    WC_TABCONTROLW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX, BS_OWNERDRAW, BS_PUSHBUTTON, CBN_DROPDOWN,
    CBN_EDITCHANGE, CBN_KILLFOCUS, CBN_SELCHANGE, CBS_AUTOHSCROLL, CBS_DROPDOWN, CBS_DROPDOWNLIST, CBS_HASSTRINGS,
    CreateWindowExW, DefWindowProcW, EN_CHANGE, ES_AUTOHSCROLL, GetParent, IDOK, SendMessageW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DRAWITEM, WM_ERASEBKGND, WM_HSCROLL, WM_NOTIFY,
    WNDCLASS_STYLES, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_CLIENTEDGE, WS_EX_CONTROLPARENT, WS_TABSTOP, WS_VISIBLE,
    WS_VSCROLL,
};
use windows_core::{PCWSTR, Result, w};

use crate::art::{self, DialogArt};
use crate::form::Form;
use crate::win;
use crate::winui::{self, OwnedBrush, scale};

pub(crate) const WIDTH: f64 = 432.0;
pub(crate) const COLLAPSED_HEIGHT: f64 = 212.0;
pub(crate) const EXPANDED_HEIGHT: f64 = 449.0;

pub(crate) const TABS: [&str; 5] = ["General", "Display", "Local Resources", "Experience", "Advanced"];

const PAGE_CLASS: PCWSTR = w!("IronRdpMstscPage");

/// Top-left origin of the `SysTabControl32` in dialog DIPs.
const TAB_LEFT: f64 = 6.0;
const TAB_TOP: f64 = 73.0;
const TAB_WIDTH: f64 = 420.0;
const TAB_HEIGHT: f64 = 330.0;

/// Logical DIP origin of a page's interior relative to the dialog, used to convert dialog coordinates into page coordinates.
const PAGE_ORIGIN_X: f64 = 8.0;
const PAGE_ORIGIN_Y: f64 = 96.0;

const COLOR_LABELS: [&str; 5] = [
    "Highest Quality (32 bit)",
    "True Color (24 bit)",
    "High Color (16 bit)",
    "High Color (15 bit)",
    "256 Colors",
];

const KEYBOARD_LABELS: [&str; 3] = [
    "On this computer",
    "On the remote computer",
    "Only when using the full screen",
];

const CONNECTION_LABELS: [&str; 7] = [
    "Modem (56 kbps)",
    "Low-speed broadband (256 kbps - 2 Mbps)",
    "Satellite (2 Mbps - 16 Mbps with high latency)",
    "High-speed broadband (2 Mbps - 10 Mbps)",
    "WAN (10 Mbps or higher with high latency)",
    "LAN (10 Mbps or higher)",
    "Detect connection quality automatically",
];

const AUTHENTICATION_LABELS: [&str; 3] = ["Connect and don't warn me", "Warn me", "Do not connect"];

pub(crate) const UNSUPPORTED_TIP: &str = "This client's remote desktop control does not support this setting.";
const PUBLIC_TIP: &str = "Public mode keeps the bitmap cache off.";
const PUBLIC_SAVE_TIP: &str = "Public mode does not save credentials.";

const SAVED_CREDS_LINK_HTML: &str = "Saved credentials will be used to connect to this computer.  You can \
    <a id=\"edit\">edit</a> or <a id=\"delete\">delete</a> these credentials.";

// Control identifiers.
pub(crate) const ID_BANNER: u16 = 1000;
pub(crate) const ID_TAB: u16 = 1001;
pub(crate) const ID_OPTIONS_BUTTON: u16 = 1002;
pub(crate) const ID_HELP_BUTTON: u16 = 1003;
pub(crate) const ID_COLLAPSED_ADDRESS: u16 = 1010;
pub(crate) const ID_COLLAPSED_LINK: u16 = 1011;
pub(crate) const ID_GENERAL_ADDRESS: u16 = 1020;
pub(crate) const ID_GENERAL_USER: u16 = 1021;
pub(crate) const ID_GENERAL_LINK: u16 = 1022;
pub(crate) const ID_ALWAYS_PROMPT: u16 = 1023;
pub(crate) const ID_ALLOW_SAVING: u16 = 1024;
pub(crate) const ID_SAVE: u16 = 1025;
pub(crate) const ID_SAVE_AS: u16 = 1026;
pub(crate) const ID_OPEN: u16 = 1027;
pub(crate) const ID_SIZE_SLIDER: u16 = 1030;
pub(crate) const ID_USE_MULTIMON: u16 = 1031;
pub(crate) const ID_COLOR_COMBO: u16 = 1032;
pub(crate) const ID_SHOW_BAR: u16 = 1033;
pub(crate) const ID_AUDIO_SETTINGS: u16 = 1040;
pub(crate) const ID_KEYBOARD_COMBO: u16 = 1041;
pub(crate) const ID_PRINTERS: u16 = 1042;
pub(crate) const ID_CLIPBOARD: u16 = 1043;
pub(crate) const ID_MORE_DEVICES: u16 = 1044;
pub(crate) const ID_CONNECTION_COMBO: u16 = 1050;
pub(crate) const ID_WALLPAPER: u16 = 1051;
pub(crate) const ID_FONT_SMOOTHING: u16 = 1052;
pub(crate) const ID_COMPOSITION: u16 = 1053;
pub(crate) const ID_FULL_WINDOW_DRAG: u16 = 1054;
pub(crate) const ID_MENU_ANIMATIONS: u16 = 1055;
pub(crate) const ID_THEMES: u16 = 1056;
pub(crate) const ID_PERSISTENT_CACHE: u16 = 1057;
pub(crate) const ID_AUTO_RECONNECT: u16 = 1058;
pub(crate) const ID_AUTH_COMBO: u16 = 1060;
pub(crate) const ID_GATEWAY_SETTINGS: u16 = 1061;
pub(crate) const ID_WEB_AUTH_UNSUPPORTED: u16 = 1062;

// Owner-draw artwork static IDs.
const ID_ART_GENERAL_MONITOR: u16 = 1100;
const ID_ART_GENERAL_FOLDER: u16 = 1101;
const ID_ART_DISPLAY_MONITOR: u16 = 1102;
const ID_ART_DISPLAY_GAUGE: u16 = 1103;
const ID_ART_RES_SPEAKER: u16 = 1104;
const ID_ART_RES_KEYBOARD: u16 = 1105;
const ID_ART_RES_DEVICES: u16 = 1106;
const ID_ART_EXP_GAUGE: u16 = 1107;
const ID_ART_ADV_SHIELD1: u16 = 1108;
const ID_ART_ADV_NETWORK: u16 = 1109;
const ID_ART_ADV_SHIELD2: u16 = 1110;

/// Actions raised by the connection dialog for [`crate::ui::Shell`] to execute.
pub(crate) enum DialogAction {
    None,
    ToggleOptions,
    Connect,
    Help,
    Save,
    SaveAs,
    Open,
    AudioSettings,
    MoreDevices,
    GatewaySettings,
    EditSaved,
    DeleteSaved,
    AddressEdited,
    TabChanged(i32),
}

struct Placed {
    hwnd: HWND,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    has_font: bool,
}

/// All native Win32 child controls of the connection dialog.
pub(crate) struct DialogView {
    dpi: Cell<u32>,
    syncing: Cell<bool>,
    visible: Cell<bool>,
    show_banner: Cell<bool>,
    expanded: Cell<bool>,
    tab_index: Cell<i32>,

    banner: HWND,
    tab: HWND,
    pages: [HWND; 5],
    page_tooltips: [HWND; 5],
    options_button: HWND,
    connect_button: HWND,
    help_button: HWND,

    // Collapsed controls (direct children of the main window).
    collapsed: Vec<HWND>,
    collapsed_address: HWND,
    collapsed_user_value: HWND,
    collapsed_notice_text: HWND,
    collapsed_notice_link: HWND,

    // General tab (page 0).
    general_address: HWND,
    general_user: HWND,
    general_notice_text: HWND,
    general_notice_link: HWND,
    always_prompt: HWND,
    allow_saving: HWND,

    // Display tab (page 1).
    size_slider: HWND,
    size_label: HWND,
    use_multimon: HWND,
    color_combo: HWND,
    show_bar: HWND,

    // Local Resources tab (page 2).
    keyboard_combo: HWND,
    printers: HWND,
    clipboard: HWND,

    // Experience tab (page 3).
    experience_manual: Vec<HWND>,
    detect_note: HWND,
    connection_combo: HWND,
    wallpaper: HWND,
    font_smoothing: HWND,
    composition: HWND,
    full_window_drag: HWND,
    menu_animations: HWND,
    themes: HWND,
    persistent_cache: HWND,
    auto_reconnect: HWND,

    // Advanced tab (page 4).
    auth_combo: HWND,

    placed: Vec<Placed>,
}

unsafe extern "system" fn page_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_ERASEBKGND => {
            let hdc = windows::Win32::Graphics::Gdi::HDC(ptr::with_exposed_provenance_mut::<c_void>(wparam.0));
            if let Ok(rect) = win::client_rect(window) {
                // SAFETY: `COLOR_WINDOW` is a standard system brush (`#FFFFFF`), matching `PAGE_BG`.
                let brush = unsafe {
                    windows::Win32::Graphics::Gdi::GetSysColorBrush(windows::Win32::Graphics::Gdi::COLOR_WINDOW)
                };
                // SAFETY: `hdc` and `rect` are valid during `WM_ERASEBKGND`.
                unsafe { FillRect(hdc, &rect, brush) };
                return LRESULT(1);
            }
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = windows::Win32::Graphics::Gdi::HDC(ptr::with_exposed_provenance_mut::<c_void>(wparam.0));
            // SAFETY: `hdc` is provided by Windows for child control painting.
            unsafe { SetBkMode(hdc, TRANSPARENT) };
            // SAFETY: `COLOR_WINDOW` is a standard system brush (`#FFFFFF`), matching `PAGE_BG`.
            let brush =
                unsafe { windows::Win32::Graphics::Gdi::GetSysColorBrush(windows::Win32::Graphics::Gdi::COLOR_WINDOW) };
            return LRESULT(brush.0.expose_provenance().cast_signed());
        }
        WM_COMMAND | WM_HSCROLL | WM_NOTIFY | WM_DRAWITEM => {
            // SAFETY: querying the parent of a live child window has no preconditions.
            if let Ok(parent) = unsafe { GetParent(window) }
                && !parent.is_invalid()
            {
                // SAFETY: forwards notifications synchronously to the dialog's main window.
                return unsafe { SendMessageW(parent, message, Some(wparam), Some(lparam)) };
            }
        }
        _ => {}
    }
    // SAFETY: forwards unmodified messages to the default procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

impl DialogView {
    pub(crate) fn create(parent: HWND, dpi: u32, font: HFONT, recent: &[String], form: &Form) -> Result<Self> {
        winui::register_class(
            PAGE_CLASS,
            Some(page_proc),
            WNDCLASS_STYLES::default(),
            HBRUSH::default(),
        )?;
        let module = winui::instance()?;
        let mut placed = Vec::new();

        let mut add = |hwnd: HWND, x: f64, y: f64, w: f64, h: f64, has_font: bool| -> HWND {
            placed.push(Placed {
                hwnd,
                x,
                y,
                w,
                h,
                has_font,
            });
            hwnd
        };

        // 1. Banner (top of dialog, also reused by ConnectingView).
        let banner = add(
            winui::create_control(
                parent,
                w!("STATIC"),
                "",
                WINDOW_STYLE(SS_OWNERDRAW.0) | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                ID_BANNER,
                None,
            )?,
            0.0,
            0.0,
            WIDTH,
            67.0,
            false,
        );

        let mk_static = |owner: HWND, text: &str, visible: bool| {
            let vis = if visible { WS_VISIBLE } else { WINDOW_STYLE(0) };
            winui::create_control(
                owner,
                w!("STATIC"),
                text,
                WINDOW_STYLE(SS_LEFT.0) | WS_CLIPSIBLINGS | vis,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                0,
                Some(font),
            )
        };
        let mk_art = |owner: HWND, id: u16| {
            winui::create_control(
                owner,
                w!("STATIC"),
                "",
                WINDOW_STYLE(SS_OWNERDRAW.0) | WS_CLIPSIBLINGS | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                id,
                None,
            )
        };
        let mk_group = |owner: HWND, title: &str| {
            winui::create_control(
                owner,
                w!("BUTTON"),
                title,
                WINDOW_STYLE(u32::try_from(BS_GROUPBOX).unwrap_or(7)) | WS_CLIPSIBLINGS | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                0,
                Some(font),
            )
        };
        let mk_push = |owner: HWND, label: &str, id: u16, default: bool, visible: bool| {
            let bs = if default { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
            let vis = if visible { WS_VISIBLE } else { WINDOW_STYLE(0) };
            winui::create_control(
                owner,
                w!("BUTTON"),
                label,
                WINDOW_STYLE(u32::try_from(bs).unwrap_or(0)) | WS_TABSTOP | WS_CLIPSIBLINGS | vis,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                id,
                Some(font),
            )
        };
        let mk_check = |owner: HWND, label: &str, id: u16, visible: bool| {
            let vis = if visible { WS_VISIBLE } else { WINDOW_STYLE(0) };
            winui::create_control(
                owner,
                w!("BUTTON"),
                label,
                WINDOW_STYLE(u32::try_from(BS_AUTOCHECKBOX).unwrap_or(3)) | WS_TABSTOP | WS_CLIPSIBLINGS | vis,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                id,
                Some(font),
            )
        };
        let mk_dropdown = |owner: HWND, labels: &[&str], id: u16| -> Result<HWND> {
            let hwnd = winui::create_control(
                owner,
                w!("COMBOBOX"),
                "",
                WINDOW_STYLE(u32::try_from(CBS_DROPDOWNLIST | CBS_HASSTRINGS).unwrap_or(0))
                    | WS_VSCROLL
                    | WS_TABSTOP
                    | WS_CLIPSIBLINGS
                    | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                id,
                Some(font),
            )?;
            winui::combo_fill_str(hwnd, labels);
            Ok(hwnd)
        };
        let mk_address = |owner: HWND, id: u16, visible: bool| -> Result<HWND> {
            let vis = if visible { WS_VISIBLE } else { WINDOW_STYLE(0) };
            let hwnd = winui::create_control(
                owner,
                w!("COMBOBOX"),
                "",
                WINDOW_STYLE(u32::try_from(CBS_DROPDOWN | CBS_AUTOHSCROLL | CBS_HASSTRINGS).unwrap_or(0))
                    | WS_VSCROLL
                    | WS_TABSTOP
                    | WS_CLIPSIBLINGS
                    | vis,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                id,
                Some(font),
            )?;
            winui::combo_fill_strings(hwnd, recent);
            Ok(hwnd)
        };
        let mk_link = |owner: HWND, id: u16| {
            winui::create_control(
                owner,
                WC_LINK,
                SAVED_CREDS_LINK_HTML,
                WINDOW_STYLE(LWS_TRANSPARENT) | WS_TABSTOP | WS_CLIPSIBLINGS,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                id,
                Some(font),
            )
        };

        // 2. Collapsed controls (direct children of main window).
        let mut collapsed = Vec::new();
        collapsed.push(add(
            mk_static(parent, "Computer:", false)?,
            11.0,
            81.5,
            72.0,
            18.0,
            true,
        ));
        let collapsed_address = add(
            mk_address(parent, ID_COLLAPSED_ADDRESS, false)?,
            87.0,
            78.0,
            252.0,
            160.0,
            true,
        );
        collapsed.push(collapsed_address);
        collapsed.push(add(
            mk_static(parent, "User name:", false)?,
            11.0,
            110.5,
            72.0,
            18.0,
            true,
        ));
        let collapsed_user_value = add(mk_static(parent, "", false)?, 85.0, 110.5, 330.0, 18.0, true);
        collapsed.push(collapsed_user_value);
        let collapsed_notice_text = add(mk_static(parent, "", false)?, 11.0, 134.0, 410.0, 36.0, true);
        let collapsed_notice_link = add(mk_link(parent, ID_COLLAPSED_LINK)?, 11.0, 134.0, 410.0, 36.0, true);

        // 3. Five dedicated page containers (`WS_EX_CONTROLPARENT`, intentionally without `WS_CLIPCHILDREN`
        //    so `WM_ERASEBKGND` clears the interior of transparent `BS_GROUPBOX` controls cleanly).
        let mut pages = [HWND::default(); 5];
        let mut page_tooltips = [HWND::default(); 5];
        for index in 0..5 {
            // SAFETY: `PAGE_CLASS` is registered and `parent` is a live window on this thread.
            let page = unsafe {
                CreateWindowExW(
                    WS_EX_CONTROLPARENT,
                    PAGE_CLASS,
                    PCWSTR::null(),
                    WS_CHILD | WS_CLIPSIBLINGS,
                    0,
                    0,
                    0,
                    0,
                    Some(parent),
                    None,
                    Some(module),
                    None,
                )?
            };
            pages[index] = page;
            page_tooltips[index] = winui::create_tooltip(page)?;
        }

        // Helper converts dialog-level DIPs to page-container-relative DIPs.
        let px = |x: f64| x - PAGE_ORIGIN_X;
        let py = |y: f64| y - PAGE_ORIGIN_Y;

        // 4. Page 0: General (inner controls created BEFORE group boxes so group boxes sit behind them).
        let p0 = pages[0];
        add(
            mk_art(p0, ID_ART_GENERAL_MONITOR)?,
            px(29.0),
            py(121.0),
            30.0,
            30.0,
            false,
        );
        add(
            mk_static(p0, "Enter the name or address of the remote computer.", true)?,
            px(78.0),
            py(119.0),
            320.0,
            18.0,
            true,
        );
        add(mk_static(p0, "Computer:", true)?, px(78.0), py(146.0), 72.0, 18.0, true);
        let general_address = add(
            mk_address(p0, ID_GENERAL_ADDRESS, true)?,
            px(154.0),
            py(142.0),
            232.0,
            160.0,
            true,
        );
        add(
            mk_static(p0, "User name:", true)?,
            px(78.0),
            py(178.0),
            72.0,
            18.0,
            true,
        );
        let general_user = add(
            winui::create_control(
                p0,
                w!("EDIT"),
                "",
                WINDOW_STYLE(u32::try_from(ES_AUTOHSCROLL).unwrap_or(0)) | WS_TABSTOP | WS_CLIPSIBLINGS | WS_VISIBLE,
                WS_EX_CLIENTEDGE,
                0,
                0,
                0,
                0,
                ID_GENERAL_USER,
                Some(font),
            )?,
            px(154.0),
            py(175.0),
            232.0,
            22.0,
            true,
        );
        let general_notice_text = add(mk_static(p0, "", false)?, px(78.0), py(204.0), 320.0, 36.0, true);
        let general_notice_link = add(mk_link(p0, ID_GENERAL_LINK)?, px(78.0), py(204.0), 320.0, 36.0, true);
        let always_prompt = add(
            mk_check(p0, "Always ask for credentials", ID_ALWAYS_PROMPT, false)?,
            px(78.0),
            py(246.0),
            320.0,
            20.0,
            true,
        );
        let allow_saving = add(
            mk_check(p0, "Allow me to save credentials", ID_ALLOW_SAVING, false)?,
            px(78.0),
            py(246.0),
            320.0,
            20.0,
            true,
        );
        if form.public {
            winui::set_enabled(allow_saving, false);
        }
        add(
            mk_art(p0, ID_ART_GENERAL_FOLDER)?,
            px(29.0),
            py(303.0),
            28.0,
            28.0,
            false,
        );
        add(
            mk_static(p0, "Save these settings to an RDP file, or open a saved one.", true)?,
            px(78.0),
            py(301.0),
            320.0,
            28.0,
            true,
        );
        add(
            mk_push(p0, "Save", ID_SAVE, false, true)?,
            px(79.0),
            py(335.0),
            103.0,
            23.0,
            true,
        );
        add(
            mk_push(p0, "Save As...", ID_SAVE_AS, false, true)?,
            px(190.0),
            py(335.0),
            102.0,
            23.0,
            true,
        );
        add(
            mk_push(p0, "Open...", ID_OPEN, false, true)?,
            px(300.0),
            py(335.0),
            102.0,
            23.0,
            true,
        );
        add(mk_group(p0, "Logon settings")?, px(13.0), py(102.0), 396.0, 175.0, true);
        add(
            mk_group(p0, "Connection settings")?,
            px(13.0),
            py(285.0),
            396.0,
            82.0,
            true,
        );
        winui::tooltip_add_rect(
            page_tooltips[0],
            p0,
            usize::from(ID_ALLOW_SAVING),
            RECT::default(),
            PUBLIC_SAVE_TIP,
        );

        // 5. Page 1: Display.
        let p1 = pages[1];
        add(
            mk_art(p1, ID_ART_DISPLAY_MONITOR)?,
            px(29.0),
            py(121.0),
            30.0,
            30.0,
            false,
        );
        add(
            mk_static(
                p1,
                "Pick the size of the remote desktop. Move the slider to the far right to use the whole screen.",
                true,
            )?,
            px(78.0),
            py(119.0),
            320.0,
            32.0,
            true,
        );
        add(mk_static(p1, "Small", true)?, px(78.0), py(156.0), 40.0, 18.0, true);
        let size_slider = add(
            winui::create_control(
                p1,
                w!("msctls_trackbar32"),
                "",
                WINDOW_STYLE(TBS_HORZ | TBS_AUTOTICKS | TBS_BOTTOM) | WS_TABSTOP | WS_CLIPSIBLINGS | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                ID_SIZE_SLIDER,
                None,
            )?,
            px(124.0),
            py(150.0),
            128.0,
            30.0,
            false,
        );
        add(mk_static(p1, "Large", true)?, px(259.0), py(156.0), 44.0, 18.0, true);
        let size_label = add(
            winui::create_control(
                p1,
                w!("STATIC"),
                "",
                WINDOW_STYLE(SS_CENTER.0) | WS_CLIPSIBLINGS | WS_VISIBLE,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                0,
                Some(font),
            )?,
            px(112.0),
            py(184.0),
            152.0,
            18.0,
            true,
        );
        let use_multimon = add(
            mk_check(p1, "Use all my monitors for the remote session", ID_USE_MULTIMON, true)?,
            px(78.0),
            py(204.0),
            320.0,
            20.0,
            true,
        );
        add(
            mk_art(p1, ID_ART_DISPLAY_GAUGE)?,
            px(29.0),
            py(262.0),
            30.0,
            30.0,
            false,
        );
        add(
            mk_static(p1, "Pick the color depth of the remote session.", true)?,
            px(78.0),
            py(259.0),
            320.0,
            18.0,
            true,
        );
        let color_combo = add(
            mk_dropdown(p1, &COLOR_LABELS, ID_COLOR_COMBO)?,
            px(78.0),
            py(280.0),
            181.0,
            140.0,
            true,
        );
        let show_bar = add(
            mk_check(
                p1,
                "Display the connection bar when I use the full screen",
                ID_SHOW_BAR,
                true,
            )?,
            px(14.0),
            py(326.0),
            386.0,
            20.0,
            true,
        );
        add(
            mk_group(p1, "Display configuration")?,
            px(13.0),
            py(102.0),
            396.0,
            132.0,
            true,
        );
        add(mk_group(p1, "Colors")?, px(13.0), py(244.0), 396.0, 74.0, true);

        // 6. Page 2: Local Resources.
        let p2 = pages[2];
        add(mk_art(p2, ID_ART_RES_SPEAKER)?, px(29.0), py(118.0), 30.0, 30.0, false);
        add(
            mk_static(p2, "Choose how sound is played and recorded.", true)?,
            px(85.0),
            py(118.0),
            310.0,
            18.0,
            true,
        );
        add(
            mk_push(p2, "Settings...", ID_AUDIO_SETTINGS, false, true)?,
            px(86.0),
            py(139.0),
            102.0,
            23.0,
            true,
        );
        add(mk_art(p2, ID_ART_RES_KEYBOARD)?, px(29.0), py(205.0), 30.0, 30.0, false);
        add(
            mk_static(p2, "Apply Windows key combinations:", true)?,
            px(85.0),
            py(190.0),
            310.0,
            18.0,
            true,
        );
        let keyboard_combo = add(
            mk_dropdown(p2, &KEYBOARD_LABELS, ID_KEYBOARD_COMBO)?,
            px(85.0),
            py(209.0),
            262.0,
            120.0,
            true,
        );
        add(
            mk_static(p2, "Example: ALT+TAB", true)?,
            px(85.0),
            py(236.0),
            260.0,
            18.0,
            true,
        );
        add(mk_art(p2, ID_ART_RES_DEVICES)?, px(29.0), py(285.0), 30.0, 30.0, false);
        add(
            mk_static(p2, "Choose the devices to share with the remote session.", true)?,
            px(85.0),
            py(279.0),
            315.0,
            20.0,
            true,
        );
        let printers = add(
            mk_check(p2, "Printers", ID_PRINTERS, true)?,
            px(85.0),
            py(304.0),
            140.0,
            20.0,
            true,
        );
        let clipboard = add(
            mk_check(p2, "Clipboard", ID_CLIPBOARD, true)?,
            px(234.0),
            py(304.0),
            140.0,
            20.0,
            true,
        );
        add(
            mk_push(p2, "More...", ID_MORE_DEVICES, false, true)?,
            px(86.0),
            py(340.0),
            102.0,
            23.0,
            true,
        );
        add(mk_group(p2, "Remote audio")?, px(13.0), py(102.0), 396.0, 68.0, true);
        add(mk_group(p2, "Keyboard")?, px(13.0), py(176.0), 396.0, 82.0, true);
        add(
            mk_group(p2, "Local devices and resources")?,
            px(13.0),
            py(264.0),
            396.0,
            110.0,
            true,
        );

        // 7. Page 3: Experience.
        let p3 = pages[3];
        add(mk_art(p3, ID_ART_EXP_GAUGE)?, px(29.0), py(128.0), 30.0, 30.0, false);
        add(
            mk_static(p3, "Pick the speed of your connection.", true)?,
            px(78.0),
            py(119.0),
            315.0,
            18.0,
            true,
        );
        let connection_combo = add(
            mk_dropdown(p3, &CONNECTION_LABELS, ID_CONNECTION_COMBO)?,
            px(78.0),
            py(138.0),
            288.0,
            180.0,
            true,
        );

        let mut experience_manual = Vec::new();
        experience_manual.push(add(
            mk_static(p3, "Allow the following:", true)?,
            px(78.0),
            py(169.0),
            280.0,
            18.0,
            true,
        ));
        let wallpaper = add(
            mk_check(p3, "Desktop background", ID_WALLPAPER, true)?,
            px(78.0),
            py(188.0),
            280.0,
            20.0,
            true,
        );
        experience_manual.push(wallpaper);
        let font_smoothing = add(
            mk_check(p3, "Font smoothing", ID_FONT_SMOOTHING, true)?,
            px(78.0),
            py(209.0),
            280.0,
            20.0,
            true,
        );
        experience_manual.push(font_smoothing);
        let composition = add(
            mk_check(p3, "Desktop composition", ID_COMPOSITION, true)?,
            px(78.0),
            py(230.0),
            280.0,
            20.0,
            true,
        );
        experience_manual.push(composition);
        let full_window_drag = add(
            mk_check(p3, "Show window contents while dragging", ID_FULL_WINDOW_DRAG, true)?,
            px(78.0),
            py(251.0),
            300.0,
            20.0,
            true,
        );
        experience_manual.push(full_window_drag);
        let menu_animations = add(
            mk_check(p3, "Menu and window animation", ID_MENU_ANIMATIONS, true)?,
            px(78.0),
            py(272.0),
            280.0,
            20.0,
            true,
        );
        experience_manual.push(menu_animations);
        let themes = add(
            mk_check(p3, "Visual styles", ID_THEMES, true)?,
            px(78.0),
            py(293.0),
            280.0,
            20.0,
            true,
        );
        experience_manual.push(themes);

        let detect_note = add(
            mk_static(
                p3,
                "The quality of the connection is measured while you are connected, and the visual features follow it.",
                false,
            )?,
            px(78.0),
            py(169.0),
            315.0,
            48.0,
            true,
        );

        let persistent_cache = add(
            mk_check(p3, "Persistent bitmap caching", ID_PERSISTENT_CACHE, true)?,
            px(14.0),
            py(330.0),
            360.0,
            20.0,
            true,
        );
        if form.public {
            winui::set_enabled(persistent_cache, false);
        }
        let auto_reconnect = add(
            mk_check(p3, "Reconnect if the connection is dropped", ID_AUTO_RECONNECT, true)?,
            px(14.0),
            py(352.0),
            360.0,
            20.0,
            true,
        );
        add(mk_group(p3, "Performance")?, px(13.0), py(102.0), 396.0, 220.0, true);
        winui::tooltip_add_rect(
            page_tooltips[3],
            p3,
            usize::from(ID_PERSISTENT_CACHE),
            RECT::default(),
            PUBLIC_TIP,
        );

        // 8. Page 4: Advanced.
        let p4 = pages[4];
        add(mk_art(p4, ID_ART_ADV_SHIELD1)?, px(29.0), py(122.0), 30.0, 30.0, false);
        add(
            mk_static(
                p4,
                "Authentication confirms that you are connecting to the computer you meant to reach. \
                 Your system's security policy decides how strict it is.",
                true,
            )?,
            px(78.0),
            py(118.0),
            318.0,
            46.0,
            true,
        );
        add(
            mk_static(p4, "If server authentication fails:", true)?,
            px(78.0),
            py(168.0),
            315.0,
            18.0,
            true,
        );
        let auth_combo = add(
            mk_dropdown(p4, &AUTHENTICATION_LABELS, ID_AUTH_COMBO)?,
            px(78.0),
            py(188.0),
            315.0,
            120.0,
            true,
        );
        add(mk_art(p4, ID_ART_ADV_NETWORK)?, px(29.0), py(244.0), 30.0, 30.0, false);
        add(
            mk_static(
                p4,
                "Reach computers behind a firewall through a Remote Desktop Gateway.",
                true,
            )?,
            px(78.0),
            py(242.0),
            318.0,
            32.0,
            true,
        );
        add(
            mk_push(p4, "Settings...", ID_GATEWAY_SETTINGS, false, true)?,
            px(79.0),
            py(277.0),
            103.0,
            23.0,
            true,
        );
        add(mk_art(p4, ID_ART_ADV_SHIELD2)?, px(29.0), py(335.0), 30.0, 30.0, false);
        let web_auth_unsupported = add(
            mk_check(
                p4,
                "Use a web account to sign in to the remote computer",
                ID_WEB_AUTH_UNSUPPORTED,
                true,
            )?,
            px(78.0),
            py(340.0),
            318.0,
            24.0,
            true,
        );
        winui::set_enabled(web_auth_unsupported, false);
        add(
            mk_group(p4, "Server authentication")?,
            px(13.0),
            py(102.0),
            396.0,
            118.0,
            true,
        );
        add(
            mk_group(p4, "Connect from anywhere")?,
            px(13.0),
            py(227.0),
            396.0,
            82.0,
            true,
        );
        add(
            mk_group(p4, "User authentication")?,
            px(13.0),
            py(317.0),
            396.0,
            62.0,
            true,
        );
        winui::tooltip_add_rect(
            page_tooltips[4],
            p4,
            usize::from(ID_WEB_AUTH_UNSUPPORTED),
            RECT::default(),
            UNSUPPORTED_TIP,
        );

        // 9. Bottom row (positioned dynamically by expanded state).
        let options_button = winui::create_control(
            parent,
            w!("BUTTON"),
            "Show Options",
            WINDOW_STYLE(u32::try_from(BS_OWNERDRAW).unwrap_or(0xB)) | WS_TABSTOP | WS_CLIPSIBLINGS,
            WINDOW_EX_STYLE::default(),
            0,
            0,
            0,
            0,
            ID_OPTIONS_BUTTON,
            Some(font),
        )?;
        let connect_id = u16::try_from(IDOK.0).unwrap_or(1);
        let connect_button = mk_push(parent, "Connect", connect_id, true, false)?;
        let help_button = mk_push(parent, "Help", ID_HELP_BUTTON, false, false)?;

        // 10. TabControl created LAST so it sits at the bottom of Z-order (paints underneath page containers)
        //     and follows Help in cyclic Tab order (Computer -> ... -> Help -> TabControl -> Computer).
        let tab = add(
            winui::create_control(
                parent,
                WC_TABCONTROLW,
                "",
                WINDOW_STYLE(TCS_TABS) | WS_CLIPSIBLINGS | WS_TABSTOP,
                WINDOW_EX_STYLE::default(),
                0,
                0,
                0,
                0,
                ID_TAB,
                Some(font),
            )?,
            TAB_LEFT,
            TAB_TOP,
            TAB_WIDTH,
            TAB_HEIGHT,
            true,
        );
        for (index, label) in TABS.iter().enumerate() {
            winui::tab_insert(tab, i32::try_from(index).unwrap_or(0), label);
        }

        let view = Self {
            dpi: Cell::new(dpi),
            syncing: Cell::new(false),
            visible: Cell::new(true),
            show_banner: Cell::new(true),
            expanded: Cell::new(form.expanded.get()),
            tab_index: Cell::new(form.tab.get()),
            banner,
            tab,
            pages,
            page_tooltips,
            options_button,
            connect_button,
            help_button,
            collapsed,
            collapsed_address,
            collapsed_user_value,
            collapsed_notice_text,
            collapsed_notice_link,
            general_address,
            general_user,
            general_notice_text,
            general_notice_link,
            always_prompt,
            allow_saving,
            size_slider,
            size_label,
            use_multimon,
            color_combo,
            show_bar,
            keyboard_combo,
            printers,
            clipboard,
            experience_manual,
            detect_note,
            connection_combo,
            wallpaper,
            font_smoothing,
            composition,
            full_window_drag,
            menu_animations,
            themes,
            persistent_cache,
            auto_reconnect,
            auth_combo,
            placed,
        };
        view.layout(dpi);
        view.sync_from_form(form);
        Ok(view)
    }

    pub(crate) fn tab_hwnd(&self) -> HWND {
        self.tab
    }

    /// Returns the currently visible Computer ComboBox, if the dialog is showing one.
    pub(crate) fn active_address_box(&self) -> Option<HWND> {
        if !self.visible.get() {
            return None;
        }
        if !self.expanded.get() {
            Some(self.collapsed_address)
        } else if self.tab_index.get() == 0 {
            Some(self.general_address)
        } else {
            None
        }
    }

    /// Focuses the Computer box if the dialog currently shows one.
    pub(crate) fn focus_address(&self) {
        if let Some(combo) = self.active_address_box() {
            let target = winui::combo_edit_hwnd(combo).unwrap_or(combo);
            // SAFETY: `target` is a live child window of this thread.
            let _ = unsafe { SetFocus(Some(target)) };
        }
    }

    pub(crate) fn set_recent(&self, recent: &[String], current_address: &str) {
        self.syncing.set(true);
        for combo in [self.collapsed_address, self.general_address] {
            winui::combo_fill_strings(combo, recent);
            winui::set_text(combo, current_address);
        }
        self.syncing.set(false);
    }

    pub(crate) fn layout(&self, dpi: u32) {
        self.dpi.set(dpi);
        for item in &self.placed {
            winui::set_rect(
                item.hwnd,
                scale(item.x, dpi),
                scale(item.y, dpi),
                scale(item.w, dpi),
                scale(item.h, dpi),
            );
        }
        let tab_outer = RECT {
            left: scale(TAB_LEFT, dpi),
            top: scale(TAB_TOP, dpi),
            right: scale(TAB_LEFT + TAB_WIDTH, dpi),
            bottom: scale(TAB_TOP + TAB_HEIGHT, dpi),
        };
        let display = winui::tab_display_rect(self.tab, tab_outer);
        for page in self.pages {
            winui::set_rect(
                page,
                display.left,
                display.top,
                (display.right - display.left).max(1),
                (display.bottom - display.top).max(1),
            );
        }
        self.layout_bottom_row(dpi);
        self.update_disabled_tooltips();
        // SAFETY: triggers a crisp banner redraw at the new DPI.
        let _ = unsafe { InvalidateRect(Some(self.banner), None, false) };
    }

    fn layout_bottom_row(&self, dpi: u32) {
        let top = if self.expanded.get() {
            EXPANDED_HEIGHT - 31.0
        } else {
            COLLAPSED_HEIGHT - 31.0
        };
        winui::set_rect(
            self.options_button,
            scale(4.0, dpi),
            scale(top, dpi),
            scale(124.0, dpi),
            scale(24.0, dpi),
        );
        winui::set_rect(
            self.connect_button,
            scale(257.0, dpi),
            scale(top, dpi),
            scale(78.0, dpi),
            scale(23.0, dpi),
        );
        winui::set_rect(
            self.help_button,
            scale(343.0, dpi),
            scale(top, dpi),
            scale(78.0, dpi),
            scale(23.0, dpi),
        );
    }

    pub(crate) fn apply_font(&self, font: HFONT) {
        for item in &self.placed {
            if item.has_font {
                winui::set_font(item.hwnd, font);
            }
        }
        winui::set_font(self.options_button, font);
        winui::set_font(self.connect_button, font);
        winui::set_font(self.help_button, font);
    }

    /// Shows or hides the dialog controls (banner visibility is controlled separately for Connecting mode).
    pub(crate) fn set_visible(&self, visible: bool, show_banner: bool, form: &Form) {
        self.visible.set(visible);
        self.show_banner.set(show_banner);
        self.refresh_visibility(form);
    }

    /// Synchronises every control's value and visibility from `form`.
    pub(crate) fn sync_from_form(&self, form: &Form) {
        self.syncing.set(true);
        self.expanded.set(form.expanded.get());
        self.tab_index.set(form.tab.get());

        let address = form.address.borrow().clone();
        winui::set_text(self.collapsed_address, &address);
        winui::set_text(self.general_address, &address);

        winui::tab_set_sel(self.tab, form.tab.get());
        winui::set_text(
            self.options_button,
            if form.expanded.get() {
                "Hide Options"
            } else {
                "Show Options"
            },
        );

        winui::trackbar_configure(self.size_slider, form.size_max(), form.size_position.get());
        winui::set_text(self.size_label, &form.size_label());
        winui::set_checked(self.use_multimon, form.use_multimon.get());
        winui::combo_set_sel(self.color_combo, form.color_index.get());
        winui::set_checked(self.show_bar, form.show_connection_bar.get());

        winui::combo_set_sel(self.keyboard_combo, form.keyboard_index.get());
        winui::set_checked(self.printers, form.redirect_printers.get());
        winui::set_checked(self.clipboard, form.redirect_clipboard.get());

        winui::combo_set_sel(self.connection_combo, form.connection_index.get());
        self.sync_experience_checks(form);
        winui::set_checked(self.persistent_cache, form.persistent_cache.get());
        winui::set_checked(self.auto_reconnect, form.auto_reconnect.get());

        winui::combo_set_sel(self.auth_combo, form.authentication_index.get());

        self.sync_credentials_section(form);
        self.layout_bottom_row(self.dpi.get());
        self.refresh_visibility(form);
        self.syncing.set(false);
    }

    fn sync_experience_checks(&self, form: &Form) {
        winui::set_checked(self.wallpaper, form.wallpaper.get());
        winui::set_checked(self.font_smoothing, form.font_smoothing.get());
        winui::set_checked(self.composition, form.composition.get());
        winui::set_checked(self.full_window_drag, form.full_window_drag.get());
        winui::set_checked(self.menu_animations, form.menu_animations.get());
        winui::set_checked(self.themes, form.themes.get());
    }

    /// Updates only the credential-related widgets (user name display, notice text/links, prompt/save checkbox).
    pub(crate) fn sync_credentials_section(&self, form: &Form) {
        let prev_syncing = self.syncing.replace(true);
        let saved = form.saved_account.borrow().clone();
        let always = form.always_prompt.get();
        let has_saved = saved.is_some();

        let shown_name = if let Some(account) = saved.as_ref().filter(|_| !always) {
            account.clone()
        } else {
            let name = form.user_name.borrow();
            if name.trim().is_empty() {
                "None specified".to_owned()
            } else {
                name.clone()
            }
        };
        winui::set_text(self.collapsed_user_value, &shown_name);

        if let Some(account) = saved.as_ref().filter(|_| !always) {
            winui::set_text(self.general_user, account);
            winui::set_enabled(self.general_user, false);
        } else {
            let user_name = form.user_name.borrow().clone();
            if winui::get_text(self.general_user).unwrap_or_default() != user_name {
                winui::set_text(self.general_user, &user_name);
            }
            winui::set_enabled(self.general_user, true);
        }

        let asking = if has_saved {
            "You will be asked for credentials when you connect. To use saved credentials, clear the following check box."
        } else {
            "You will be asked for credentials when you connect."
        };
        winui::set_text(self.collapsed_notice_text, asking);
        winui::set_text(self.general_notice_text, asking);

        winui::set_checked(self.always_prompt, always);
        winui::set_checked(self.allow_saving, form.allow_saving.get());

        self.syncing.set(prev_syncing);
        self.refresh_visibility(form);
    }

    fn refresh_visibility(&self, form: &Form) {
        let visible = self.visible.get();
        let expanded = self.expanded.get();
        let tab = self.tab_index.get();
        let has_saved = form.saved_account.borrow().is_some();
        let using_saved = has_saved && !form.always_prompt.get();

        winui::show(self.banner, self.show_banner.get());
        winui::show(self.tab, visible && expanded);
        winui::show(self.options_button, visible);
        winui::show(self.connect_button, visible);
        winui::show(self.help_button, visible);

        let show_collapsed = visible && !expanded;
        for &h in &self.collapsed {
            winui::show(h, show_collapsed);
        }
        winui::show(self.collapsed_notice_text, show_collapsed && !using_saved);
        winui::show(self.collapsed_notice_link, show_collapsed && using_saved);

        // General tab sub-visibility.
        winui::show(self.general_notice_text, !using_saved);
        winui::show(self.general_notice_link, using_saved);
        winui::show(self.always_prompt, has_saved);
        winui::show(self.allow_saving, !has_saved);

        // Experience tab manual vs auto-detect sub-visibility.
        let manual = form.connection_index.get() != 6;
        for &h in &self.experience_manual {
            winui::show(h, manual);
        }
        winui::show(self.detect_note, !manual);

        // Show only the active page container when expanded; hiding a page atomically hides all of its controls.
        for (index, &page) in self.pages.iter().enumerate() {
            let active = visible && expanded && i32::try_from(index).unwrap_or(-1) == tab;
            winui::show(page, active);
            if active {
                // SAFETY: ensures the newly shown page repaints cleanly over the tab sheet.
                let _ = unsafe { InvalidateRect(Some(page), None, true) };
            }
        }

        self.update_disabled_tooltips();
    }

    fn update_disabled_tooltips(&self) {
        let dpi = self.dpi.get();
        let rect_of = |active: bool, x: f64, y: f64, w: f64, h: f64| {
            if active {
                RECT {
                    left: scale(x - PAGE_ORIGIN_X, dpi),
                    top: scale(y - PAGE_ORIGIN_Y, dpi),
                    right: scale(x - PAGE_ORIGIN_X + w, dpi),
                    bottom: scale(y - PAGE_ORIGIN_Y + h, dpi),
                }
            } else {
                RECT::default()
            }
        };
        let allow_disabled = !win::is_enabled(self.allow_saving);
        let cache_disabled = !win::is_enabled(self.persistent_cache);
        // SAFETY: `IsWindowVisible` has no preconditions on a live HWND.
        let allow_visible =
            unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(self.allow_saving) }.as_bool();
        winui::tooltip_update_rect(
            self.page_tooltips[0],
            self.pages[0],
            usize::from(ID_ALLOW_SAVING),
            rect_of(allow_visible && allow_disabled, 78.0, 246.0, 320.0, 20.0),
        );
        winui::tooltip_update_rect(
            self.page_tooltips[3],
            self.pages[3],
            usize::from(ID_PERSISTENT_CACHE),
            rect_of(cache_disabled, 14.0, 330.0, 360.0, 20.0),
        );
        winui::tooltip_update_rect(
            self.page_tooltips[4],
            self.pages[4],
            usize::from(ID_WEB_AUTH_UNSUPPORTED),
            rect_of(true, 78.0, 340.0, 318.0, 24.0),
        );
    }

    pub(crate) fn on_command(&self, id: u16, code: u16, form: &Form) -> DialogAction {
        if self.syncing.get() {
            return DialogAction::None;
        }
        let clicked = u16::try_from(BN_CLICKED).unwrap_or(0);
        let sel_change = u16::try_from(CBN_SELCHANGE).unwrap_or(1);
        let edit_change = u16::try_from(CBN_EDITCHANGE).unwrap_or(5);
        let dropdown = u16::try_from(CBN_DROPDOWN).unwrap_or(7);
        let kill_focus = u16::try_from(CBN_KILLFOCUS).unwrap_or(4);
        let en_change = u16::try_from(EN_CHANGE).unwrap_or(0x0300);

        match id {
            ID_OPTIONS_BUTTON if code == clicked => DialogAction::ToggleOptions,
            id if id == u16::try_from(IDOK.0).unwrap_or(1) && code == clicked => DialogAction::Connect,
            ID_HELP_BUTTON if code == clicked => DialogAction::Help,
            ID_SAVE if code == clicked => DialogAction::Save,
            ID_SAVE_AS if code == clicked => DialogAction::SaveAs,
            ID_OPEN if code == clicked => DialogAction::Open,
            ID_AUDIO_SETTINGS if code == clicked => DialogAction::AudioSettings,
            ID_MORE_DEVICES if code == clicked => DialogAction::MoreDevices,
            ID_GATEWAY_SETTINGS if code == clicked => DialogAction::GatewaySettings,

            ID_COLLAPSED_ADDRESS | ID_GENERAL_ADDRESS => {
                let combo = if id == ID_COLLAPSED_ADDRESS {
                    self.collapsed_address
                } else {
                    self.general_address
                };
                if code == dropdown {
                    winui::combo_highlight_matching_item(combo);
                    DialogAction::None
                } else if code == edit_change || code == sel_change || code == kill_focus {
                    DialogAction::AddressEdited
                } else {
                    DialogAction::None
                }
            }
            ID_GENERAL_USER if code == en_change => {
                if let Ok(text) = winui::get_text(self.general_user) {
                    *form.user_name.borrow_mut() = text;
                }
                DialogAction::None
            }
            ID_ALWAYS_PROMPT if code == clicked => {
                form.always_prompt.set(winui::is_checked(self.always_prompt));
                self.sync_credentials_section(form);
                DialogAction::None
            }
            ID_ALLOW_SAVING if code == clicked => {
                form.allow_saving.set(winui::is_checked(self.allow_saving));
                DialogAction::None
            }
            ID_USE_MULTIMON if code == clicked => {
                form.use_multimon.set(winui::is_checked(self.use_multimon));
                DialogAction::None
            }
            ID_COLOR_COMBO if code == sel_change => {
                let sel = winui::combo_get_sel(self.color_combo);
                if sel >= 0 {
                    form.color_index.set(sel);
                }
                DialogAction::None
            }
            ID_SHOW_BAR if code == clicked => {
                form.show_connection_bar.set(winui::is_checked(self.show_bar));
                DialogAction::None
            }
            ID_KEYBOARD_COMBO if code == sel_change => {
                let sel = winui::combo_get_sel(self.keyboard_combo);
                if sel >= 0 {
                    form.keyboard_index.set(sel);
                }
                DialogAction::None
            }
            ID_PRINTERS if code == clicked => {
                form.redirect_printers.set(winui::is_checked(self.printers));
                DialogAction::None
            }
            ID_CLIPBOARD if code == clicked => {
                form.redirect_clipboard.set(winui::is_checked(self.clipboard));
                DialogAction::None
            }
            ID_CONNECTION_COMBO if code == sel_change => {
                let sel = winui::combo_get_sel(self.connection_combo);
                if sel >= 0 {
                    form.connection_index.set(sel);
                    form.apply_connection_preset();
                    self.syncing.set(true);
                    self.sync_experience_checks(form);
                    self.syncing.set(false);
                    self.refresh_visibility(form);
                }
                DialogAction::None
            }
            ID_WALLPAPER if code == clicked => {
                form.wallpaper.set(winui::is_checked(self.wallpaper));
                DialogAction::None
            }
            ID_FONT_SMOOTHING if code == clicked => {
                form.font_smoothing.set(winui::is_checked(self.font_smoothing));
                DialogAction::None
            }
            ID_COMPOSITION if code == clicked => {
                form.composition.set(winui::is_checked(self.composition));
                DialogAction::None
            }
            ID_FULL_WINDOW_DRAG if code == clicked => {
                form.full_window_drag.set(winui::is_checked(self.full_window_drag));
                DialogAction::None
            }
            ID_MENU_ANIMATIONS if code == clicked => {
                form.menu_animations.set(winui::is_checked(self.menu_animations));
                DialogAction::None
            }
            ID_THEMES if code == clicked => {
                form.themes.set(winui::is_checked(self.themes));
                DialogAction::None
            }
            ID_PERSISTENT_CACHE if code == clicked => {
                form.persistent_cache.set(winui::is_checked(self.persistent_cache));
                DialogAction::None
            }
            ID_AUTO_RECONNECT if code == clicked => {
                form.auto_reconnect.set(winui::is_checked(self.auto_reconnect));
                DialogAction::None
            }
            ID_AUTH_COMBO if code == sel_change => {
                let sel = winui::combo_get_sel(self.auth_combo);
                if sel >= 0 {
                    form.authentication_index.set(sel);
                }
                DialogAction::None
            }
            _ => DialogAction::None,
        }
    }

    pub(crate) fn on_hscroll(&self, source: HWND, form: &Form) {
        if source != self.size_slider || self.syncing.get() {
            return;
        }
        let pos = winui::trackbar_get_pos(self.size_slider);
        form.size_position.set(pos);
        winui::set_text(self.size_label, &form.size_label());
    }

    pub(crate) fn on_tab_sel_change(&self) -> DialogAction {
        let sel = winui::tab_get_sel(self.tab);
        DialogAction::TabChanged(sel)
    }

    pub(crate) fn on_link_click(link_id: &str) -> DialogAction {
        match link_id {
            "edit" => DialogAction::EditSaved,
            "delete" => DialogAction::DeleteSaved,
            _ => DialogAction::None,
        }
    }

    /// Paints owner-draw controls (banner, dialog artwork icons, and the Show/Hide Options chevron button).
    pub(crate) fn on_draw_item(&self, item: &DRAWITEMSTRUCT, font: HFONT, page_brush: HBRUSH) -> bool {
        let id = u16::try_from(item.CtlID).unwrap_or(0);
        let dpi = self.dpi.get();
        if id == ID_BANNER {
            art::draw_banner(item.hDC, item.rcItem, dpi);
            return true;
        }
        if id == ID_OPTIONS_BUTTON {
            let expanded = self.expanded.get();
            let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
            let (bg_color, bg_argb) = if pressed {
                (COLORREF(0x00E6_E6E6), 0xFFE6_E6E6)
            } else {
                (winui::DIALOG_BG, 0xFFF0_F0F0)
            };
            let bg = OwnedBrush::solid(bg_color);
            // SAFETY: `item.hDC` and `item.rcItem` are valid during `WM_DRAWITEM`.
            unsafe { FillRect(item.hDC, &item.rcItem, bg.handle()) };
            let chevron_size = scale(16.0, dpi);
            let chevron_top = item.rcItem.top + (item.rcItem.bottom - item.rcItem.top - chevron_size) / 2;
            let chevron_rect = RECT {
                left: item.rcItem.left + scale(2.0, dpi),
                top: chevron_top,
                right: item.rcItem.left + scale(2.0, dpi) + chevron_size,
                bottom: chevron_top + chevron_size,
            };
            art::draw_options_chevron(item.hDC, chevron_rect, expanded, bg_argb);

            let label = if expanded { "Hide Options" } else { "Show Options" };
            let mut wide: Vec<u16> = label.encode_utf16().collect();
            let mut text_rect = RECT {
                left: chevron_rect.right + scale(6.0, dpi),
                top: item.rcItem.top,
                right: item.rcItem.right,
                bottom: item.rcItem.bottom,
            };
            // SAFETY: `item.hDC` is live.
            let old_font = unsafe { SelectObject(item.hDC, font.into()) };
            // SAFETY: `item.hDC` is live.
            unsafe { SetBkMode(item.hDC, TRANSPARENT) };
            // SAFETY: `item.hDC` is live.
            unsafe { SetTextColor(item.hDC, COLORREF(0x0000_0000)) };
            // SAFETY: `item.hDC`, `wide` and `text_rect` are valid.
            unsafe {
                DrawTextW(
                    item.hDC,
                    &mut wide,
                    &mut text_rect,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
            }
            // SAFETY: restores the prior font.
            unsafe { SelectObject(item.hDC, old_font) };
            if item.itemState.0 & ODS_FOCUS.0 != 0 {
                let focus_rect = RECT {
                    left: item.rcItem.left + 1,
                    top: item.rcItem.top + 1,
                    right: item.rcItem.right - 1,
                    bottom: item.rcItem.bottom - 1,
                };
                // SAFETY: `item.hDC` and `focus_rect` are valid.
                let _ = unsafe { DrawFocusRect(item.hDC, &focus_rect) };
            }
            return true;
        }
        let art = match id {
            ID_ART_GENERAL_MONITOR | ID_ART_DISPLAY_MONITOR => Some(DialogArt::RemoteMonitor),
            ID_ART_GENERAL_FOLDER => Some(DialogArt::Folder),
            ID_ART_DISPLAY_GAUGE | ID_ART_EXP_GAUGE => Some(DialogArt::Gauge),
            ID_ART_RES_SPEAKER => Some(DialogArt::Speaker),
            ID_ART_RES_KEYBOARD => Some(DialogArt::Keyboard),
            ID_ART_RES_DEVICES => Some(DialogArt::Devices),
            ID_ART_ADV_SHIELD1 | ID_ART_ADV_SHIELD2 => Some(DialogArt::Shield),
            ID_ART_ADV_NETWORK => Some(DialogArt::Network),
            _ => None,
        };
        if let Some(art) = art {
            // SAFETY: clears the icon rectangle to the tab page background before Direct2D paints.
            unsafe { FillRect(item.hDC, &item.rcItem, page_brush) };
            art::draw_dialog_art(item.hDC, item.rcItem, art, 0xFFFF_FFFF);
            return true;
        }
        false
    }
}
