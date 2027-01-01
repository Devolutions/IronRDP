#![cfg_attr(doc, doc = include_str!("../README.md"))]

use core::fmt;
use std::sync::Arc;

use ironrdp_rdpepnp::client::PnpBackend;
use ironrdp_rdpepnp::pdu::info::DeviceDescription;

#[cfg(windows)]
mod win32;

/// A Plug and Play device of this computer that a session can redirect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPnpDevice {
    /// The device instance ID, which [`NativePnpDevices::new`] takes.
    pub instance_id: String,
    /// The friendly name of the device, or its description.
    pub name: String,
}

/// Lists the present MTP and PTP devices, each once. It can take a while.
///
/// Returns an empty list on systems other than Windows.
pub fn local_devices() -> std::io::Result<Vec<LocalPnpDevice>> {
    #[cfg(windows)]
    {
        Ok(win32::devices()?
            .into_iter()
            .map(|device| LocalPnpDevice {
                instance_id: device.instance_id,
                name: device.name,
            })
            .collect())
    }
    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

/// Creates the backend of one connection.
pub type PnpBackendFactory = Arc<dyn Fn() -> Box<dyn PnpBackend> + Send + Sync>;

/// The redirection of chosen devices of this computer: what to announce to the server, and the backend that runs
/// their I/O.
#[derive(Clone)]
pub struct NativePnpDevices {
    /// The descriptions of the devices, with client device IDs from 1.
    pub devices: Vec<DeviceDescription>,
    /// Creates a backend that opens the devices of [`Self::devices`].
    pub backend: PnpBackendFactory,
}

impl NativePnpDevices {
    /// The redirection of the present devices whose instance IDs are in `instance_ids`.
    ///
    /// Returns `None` when none of them is present, when the devices cannot be listed, and on systems other than
    /// Windows.
    pub fn new<S: AsRef<str>>(instance_ids: &[S]) -> Option<Self> {
        #[cfg(windows)]
        {
            win32::redirection(instance_ids)
        }
        #[cfg(not(windows))]
        {
            let _ = instance_ids;
            None
        }
    }
}

impl fmt::Debug for NativePnpDevices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativePnpDevices")
            .field("devices", &self.devices)
            .finish_non_exhaustive()
    }
}
