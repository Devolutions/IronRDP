//! The OLE container site that hosts the control inside the application window.
//!
//! The control creates its own child window under `parent`, so the site only has to agree to in-place activation and report the parent window.

#![expect(
    clippy::inline_always,
    clippy::as_pointer_underscore,
    reason = "the `implement` macro generates this code"
)]

use core::cell::Cell;

use windows::Win32::Foundation::{E_NOTIMPL, HWND, POINTL, RECT, S_FALSE, SIZE};
use windows::Win32::System::Com::{IDispatch, IMoniker};
use windows::Win32::System::Ole::{
    IOleClientSite, IOleClientSite_Impl, IOleContainer, IOleControlSite, IOleControlSite_Impl, IOleInPlaceFrame,
    IOleInPlaceSite, IOleInPlaceSite_Impl, IOleInPlaceUIWindow, IOleWindow_Impl, KEYMODIFIERS, OLEGETMONIKER,
    OLEINPLACEFRAMEINFO, OLEWHICHMK, POINTF, XFORMCOORDS,
};
use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, HACCEL, MSG};
use windows_core::{BOOL, Error, OutRef, Result, implement};

#[implement(IOleClientSite, IOleInPlaceSite, IOleControlSite)]
pub(crate) struct Site {
    parent: HWND,
    rect: Cell<RECT>,
}

impl Site {
    pub(crate) fn new(parent: HWND, rect: RECT) -> Self {
        Self {
            parent,
            rect: Cell::new(rect),
        }
    }

    pub(crate) fn set_rect(&self, rect: RECT) {
        self.rect.set(rect);
    }

    pub(crate) fn rect(&self) -> RECT {
        self.rect.get()
    }
}

impl IOleClientSite_Impl for Site_Impl {
    fn SaveObject(&self) -> Result<()> {
        Ok(())
    }

    fn GetMoniker(&self, _assign: &OLEGETMONIKER, _which: &OLEWHICHMK) -> Result<IMoniker> {
        Err(Error::from_hresult(E_NOTIMPL))
    }

    fn GetContainer(&self) -> Result<IOleContainer> {
        Err(Error::from_hresult(E_NOTIMPL))
    }

    fn ShowObject(&self) -> Result<()> {
        Ok(())
    }

    fn OnShowWindow(&self, _show: BOOL) -> Result<()> {
        Ok(())
    }

    fn RequestNewObjectLayout(&self) -> Result<()> {
        Ok(())
    }
}

impl IOleWindow_Impl for Site_Impl {
    fn GetWindow(&self) -> Result<HWND> {
        Ok(self.parent)
    }

    fn ContextSensitiveHelp(&self, _enter_mode: BOOL) -> Result<()> {
        Ok(())
    }
}

#[expect(
    clippy::renamed_function_params,
    reason = "the trait uses Windows SDK parameter names, which are less readable"
)]
impl IOleInPlaceSite_Impl for Site_Impl {
    fn CanInPlaceActivate(&self) -> Result<()> {
        Ok(())
    }

    fn OnInPlaceActivate(&self) -> Result<()> {
        Ok(())
    }

    fn OnUIActivate(&self) -> Result<()> {
        Ok(())
    }

    fn GetWindowContext(
        &self,
        _frame: OutRef<'_, IOleInPlaceFrame>,
        _document: OutRef<'_, IOleInPlaceUIWindow>,
        position: *mut RECT,
        clip: *mut RECT,
        frame_info: *mut OLEINPLACEFRAMEINFO,
    ) -> Result<()> {
        let rect = self.rect.get();
        // SAFETY: the control passes a valid out pointer, or null.
        if let Some(position) = unsafe { position.as_mut() } {
            *position = rect;
        }
        // SAFETY: the control passes a valid out pointer, or null.
        if let Some(clip) = unsafe { clip.as_mut() } {
            *clip = rect;
        }
        // SAFETY: the control passes a valid out pointer, or null.
        if let Some(info) = unsafe { frame_info.as_mut() } {
            // The frame and document interfaces stay null: the application has no menus, toolbars or border space to negotiate.
            // UNTESTED: the Windows control accepts null frame and document interfaces in every flow, though connect, resize, full screen, input and close were the only ones tried.
            // Give the control a frame object if a flow that negotiates border space ever fails with it.
            // The control still needs a frame window and a statement that the container has no accelerators.
            // SAFETY: `parent` is the window that hosts the control.
            let frame = unsafe { GetAncestor(self.parent, GA_ROOT) };
            *info = OLEINPLACEFRAMEINFO {
                cb: u32::try_from(size_of::<OLEINPLACEFRAMEINFO>()).unwrap_or_default(),
                fMDIApp: false.into(),
                hwndFrame: if frame.is_invalid() { self.parent } else { frame },
                haccel: HACCEL::default(),
                cAccelEntries: 0,
            };
        }
        Ok(())
    }

    fn Scroll(&self, _extent: &SIZE) -> Result<()> {
        Err(Error::from_hresult(E_NOTIMPL))
    }

    fn OnUIDeactivate(&self, _undoable: BOOL) -> Result<()> {
        Ok(())
    }

    fn OnInPlaceDeactivate(&self) -> Result<()> {
        Ok(())
    }

    fn DiscardUndoState(&self) -> Result<()> {
        Ok(())
    }

    fn DeactivateAndUndo(&self) -> Result<()> {
        Ok(())
    }

    fn OnPosRectChange(&self, position: *const RECT) -> Result<()> {
        // SAFETY: the control passes a pointer that is valid for the duration of the call, or null.
        if let Some(position) = unsafe { position.as_ref() } {
            self.rect.set(*position);
        }
        Ok(())
    }
}

impl IOleControlSite_Impl for Site_Impl {
    fn OnControlInfoChanged(&self) -> Result<()> {
        Ok(())
    }

    fn LockInPlaceActive(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }

    fn GetExtendedControl(&self) -> Result<IDispatch> {
        Err(Error::from_hresult(E_NOTIMPL))
    }

    fn TransformCoords(&self, _himetric: *mut POINTL, _container: *mut POINTF, _flags: &XFORMCOORDS) -> Result<()> {
        Err(Error::from_hresult(E_NOTIMPL))
    }

    fn TranslateAccelerator(&self, _message: *const MSG, _modifiers: KEYMODIFIERS) -> Result<()> {
        // The container has no accelerators; S_FALSE tells the control to process the key itself.
        Err(Error::from_hresult(S_FALSE))
    }

    fn OnFocus(&self, _got_focus: BOOL) -> Result<()> {
        Ok(())
    }

    fn ShowPropertyFrame(&self) -> Result<()> {
        Err(Error::from_hresult(E_NOTIMPL))
    }
}
