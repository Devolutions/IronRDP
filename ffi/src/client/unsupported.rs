//! Where `ironrdp-client` does not run: a session cannot be created, and there are no devices.

use core::time::Duration;

use ironrdp::pdu::input::fast_path::FastPathInputEvent;

use super::{ConfigState, EventData, LocalDevice};
use crate::error::WrongOSError;
use crate::error::ffi::IronRdpError;

const PLATFORMS: &str = "Windows, Linux or macOS";

/// Has no values.
pub(crate) enum Session {}

impl Session {
    pub(crate) fn new(_: &ConfigState) -> Result<Self, Box<IronRdpError>> {
        Err(WrongOSError::expected_platform(PLATFORMS).into())
    }

    pub(crate) fn attach_native_clipboard(&self) -> Result<NativeClipboard, Box<IronRdpError>> {
        match *self {}
    }

    pub(crate) fn start(&self) -> Result<(), Box<IronRdpError>> {
        match *self {}
    }

    pub(crate) fn next_event(&self, _: Duration) -> Option<EventData> {
        match *self {}
    }

    pub(crate) fn is_ended(&self) -> bool {
        match *self {}
    }

    pub(crate) fn close(&self, _: bool) {
        match *self {}
    }

    pub(crate) fn send_fast_path(&self, _: Vec<FastPathInputEvent>) {
        match *self {}
    }

    pub(crate) fn resize(&self, _: u16, _: u16, _: u32) {
        match *self {}
    }
}

/// Has no values.
pub(crate) enum NativeClipboard {}

impl NativeClipboard {
    pub(crate) fn poll(&self) {
        match *self {}
    }
}

pub(crate) fn usb_devices() -> Result<Vec<LocalDevice>, Box<IronRdpError>> {
    Ok(Vec::new())
}

pub(crate) fn pnp_devices() -> Result<Vec<LocalDevice>, Box<IronRdpError>> {
    Ok(Vec::new())
}
