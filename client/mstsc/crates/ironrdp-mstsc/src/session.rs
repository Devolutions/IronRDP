//! The native Win32 panel shown while a connection is being made.

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::System::SystemServices::SS_LEFT;
use windows::Win32::UI::Controls::{PBM_SETMARQUEE, PBS_MARQUEE, PROGRESS_CLASSW};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{BS_PUSHBUTTON, SendMessageW, WINDOW_EX_STYLE, WINDOW_STYLE, WS_TABSTOP};
use windows_core::{Result, w};

use crate::dialog::WIDTH;
use crate::winui::{self, scale};

/// Child controls of the connecting panel hosted inside the main window.
pub(crate) struct ConnectingView {
    heading: HWND,
    address: HWND,
    status: HWND,
    progress: HWND,
    cancel: HWND,
}

impl ConnectingView {
    pub(crate) fn create(parent: HWND, dpi: u32, font: HFONT, bold_font: HFONT) -> Result<Self> {
        let heading = winui::create_control(
            parent,
            w!("STATIC"),
            "Connecting to:",
            WINDOW_STYLE(SS_LEFT.0),
            WINDOW_EX_STYLE::default(),
            0,
            0,
            0,
            0,
            0,
            Some(font),
        )?;
        let address = winui::create_control(
            parent,
            w!("STATIC"),
            "",
            WINDOW_STYLE(SS_LEFT.0),
            WINDOW_EX_STYLE::default(),
            0,
            0,
            0,
            0,
            0,
            Some(bold_font),
        )?;
        let status = winui::create_control(
            parent,
            w!("STATIC"),
            "",
            WINDOW_STYLE(SS_LEFT.0),
            WINDOW_EX_STYLE::default(),
            0,
            0,
            0,
            0,
            0,
            Some(font),
        )?;
        let progress = winui::create_control(
            parent,
            PROGRESS_CLASSW,
            "",
            WINDOW_STYLE(PBS_MARQUEE),
            WINDOW_EX_STYLE::default(),
            0,
            0,
            0,
            0,
            0,
            None,
        )?;
        let cancel = winui::create_control(
            parent,
            w!("BUTTON"),
            "Cancel",
            winui::style(BS_PUSHBUTTON) | WS_TABSTOP,
            WINDOW_EX_STYLE::default(),
            0,
            0,
            0,
            0,
            winui::ID_CANCEL,
            Some(font),
        )?;
        let view = Self {
            heading,
            address,
            status,
            progress,
            cancel,
        };
        view.layout(dpi);
        view.set_visible(false);
        Ok(view)
    }

    pub(crate) fn layout(&self, dpi: u32) {
        let content_w = scale(WIDTH - 32.0, dpi);
        winui::set_rect(
            self.heading,
            scale(16.0, dpi),
            scale(84.0, dpi),
            content_w,
            scale(18.0, dpi),
        );
        winui::set_rect(
            self.address,
            scale(16.0, dpi),
            scale(104.0, dpi),
            content_w,
            scale(18.0, dpi),
        );
        winui::set_rect(
            self.status,
            scale(16.0, dpi),
            scale(126.0, dpi),
            content_w,
            scale(18.0, dpi),
        );
        winui::set_rect(
            self.progress,
            scale(16.0, dpi),
            scale(152.0, dpi),
            content_w,
            scale(12.0, dpi),
        );
        winui::set_rect(
            self.cancel,
            scale(WIDTH - 94.0, dpi),
            scale(176.0, dpi),
            scale(78.0, dpi),
            scale(23.0, dpi),
        );
    }

    pub(crate) fn apply_fonts(&self, font: HFONT, bold_font: HFONT) {
        winui::set_font(self.heading, font);
        winui::set_font(self.address, bold_font);
        winui::set_font(self.status, font);
        winui::set_font(self.cancel, font);
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        for hwnd in [self.heading, self.address, self.status, self.progress, self.cancel] {
            winui::show(hwnd, visible);
        }
        // SAFETY: `self.progress` is a live marquee progress bar control.
        unsafe {
            SendMessageW(
                self.progress,
                PBM_SETMARQUEE,
                Some(WPARAM(usize::from(visible))),
                Some(LPARAM(30)),
            );
        }
    }

    pub(crate) fn set_address(&self, text: &str) {
        winui::set_text(self.address, text);
    }

    pub(crate) fn set_status(&self, text: &str) {
        winui::set_text(self.status, text);
    }

    pub(crate) fn focus_cancel(&self) {
        // SAFETY: `self.cancel` is a live visible child control of the main window.
        let _ = unsafe { SetFocus(Some(self.cancel)) };
    }
}
