//! The Windows 365 Boot and Switch launch modes, and the local redirection policy of Switch.
//!
//! Windows App launches a Cloud PC in Boot or Switch mode when its launch parameters name the partner mode
//! `boottocloud` or `fastswitch`; see [`CloudPcLaunchMode`] and "[Boot and Switch launch modes]". These are launch
//! parameters, not `.rdp` properties.
//!
//! When it launches a Cloud PC in Switch mode, Windows App reads one `REG_DWORD` per device class from
//! `HKEY_CURRENT_USER\Software\Microsoft\Windows NT\CurrentVersion\CloudPCSettings` and turns off the redirection of
//! every class whose value is 0, whatever the connection file asks for. A missing value allows the redirection; any
//! other error reading a value fails the launch. See "[Boot and Switch redirection policy]".
//!
//! [Boot and Switch launch modes]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-w365/PROTOCOL.md#boot-and-switch-launch-modes
//! [Boot and Switch redirection policy]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-w365/PROTOCOL.md#boot-and-switch-redirection-policy

use std::io;

use tracing::debug;

use crate::config::ChannelConfig;

/// How Windows App launched a Windows 365 Cloud PC, from its `LaunchPartnerMode` launch parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CloudPcLaunchMode {
    /// Windows 365 Boot: the partner mode `boottocloud`.
    BootToCloud,
    /// Windows 365 Switch: the partner mode `fastswitch`.
    FastSwitch,
}

impl CloudPcLaunchMode {
    /// The partner mode that selects [`Self::BootToCloud`].
    pub const BOOT_TO_CLOUD: &'static str = "boottocloud";
    /// The partner mode that selects [`Self::FastSwitch`].
    pub const FAST_SWITCH: &'static str = "fastswitch";

    /// Reads a `LaunchPartnerMode` launch parameter, ignoring ASCII case as Windows App does ("[Selecting the mode]").
    ///
    /// Windows App also requires a nonempty launch URI before it treats a launch as Boot or Switch; this function
    /// checks only the mode.
    ///
    /// [Selecting the mode]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-w365/PROTOCOL.md#selecting-the-mode
    pub fn from_partner_mode(mode: &str) -> Option<Self> {
        if mode.eq_ignore_ascii_case(Self::BOOT_TO_CLOUD) {
            Some(Self::BootToCloud)
        } else if mode.eq_ignore_ascii_case(Self::FAST_SWITCH) {
            Some(Self::FastSwitch)
        } else {
            None
        }
    }

    /// Whether this launch applies the [`CloudPcRedirectionPolicy`], which Windows App applies in Switch mode only
    /// ("[Switch mode only]").
    ///
    /// [Switch mode only]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-w365/PROTOCOL.md#switch-mode-only
    pub fn applies_redirection_policy(self) -> bool {
        matches!(self, Self::FastSwitch)
    }
}

/// The registry key, under `HKEY_CURRENT_USER`, that holds the policy values.
pub const REGISTRY_KEY: &str = r"Software\Microsoft\Windows NT\CurrentVersion\CloudPCSettings";

/// The device classes a Windows 365 Switch launch may redirect, each allowed unless its value is 0
/// ("[Boot and Switch redirection policy]").
///
/// [Boot and Switch redirection policy]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-w365/PROTOCOL.md#boot-and-switch-redirection-policy
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloudPcRedirectionPolicy {
    /// `AllowClipboardRedirection`: the clipboard.
    pub clipboard: bool,
    /// `AllowPrinterRedirection`: printers, including Easy Print.
    pub printers: bool,
    /// `AllowLocalHardDriveRedirection`: local drives.
    pub drives: bool,
    /// `AllowMicrophoneRedirection`: audio capture.
    pub microphone: bool,
    /// `AllowLocationRedirection`: the location channel.
    pub location: bool,
    /// `AllowCameraRedirection`: cameras.
    pub camera: bool,
    /// `AllowSmartCardRedirection`: smart cards.
    pub smart_card: bool,
    /// `AllowUSBPortsRedirection`: USB devices.
    pub usb: bool,
    /// `AllowCOMPortsRedirection`: serial and parallel ports.
    pub com_ports: bool,
}

type Field = fn(&mut CloudPcRedirectionPolicy) -> &mut bool;

/// The values Windows App reads, in its order.
const VALUES: [(&str, Field); 9] = [
    ("AllowClipboardRedirection", |p| &mut p.clipboard),
    ("AllowPrinterRedirection", |p| &mut p.printers),
    ("AllowLocalHardDriveRedirection", |p| &mut p.drives),
    ("AllowMicrophoneRedirection", |p| &mut p.microphone),
    ("AllowLocationRedirection", |p| &mut p.location),
    ("AllowCameraRedirection", |p| &mut p.camera),
    ("AllowSmartCardRedirection", |p| &mut p.smart_card),
    ("AllowUSBPortsRedirection", |p| &mut p.usb),
    ("AllowCOMPortsRedirection", |p| &mut p.com_ports),
];

impl Default for CloudPcRedirectionPolicy {
    /// Allows every redirection, as when the registry key is missing.
    fn default() -> Self {
        Self {
            clipboard: true,
            printers: true,
            drives: true,
            microphone: true,
            location: true,
            camera: true,
            smart_card: true,
            usb: true,
            com_ports: true,
        }
    }
}

impl CloudPcRedirectionPolicy {
    /// Builds the policy from the `REG_DWORD` value `lookup` returns for each value name: `None` when the value is
    /// missing, which allows the redirection, and `Some(0)` to forbid it.
    ///
    /// The first error `lookup` returns fails the whole policy, as it fails the launch in Windows App
    /// ("[Boot and Switch redirection policy]").
    ///
    /// [Boot and Switch redirection policy]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-w365/PROTOCOL.md#boot-and-switch-redirection-policy
    pub fn from_values(lookup: &mut dyn FnMut(&str) -> io::Result<Option<u32>>) -> io::Result<Self> {
        let mut policy = Self::default();
        for (name, field) in VALUES {
            if lookup(name)? == Some(0) {
                *field(&mut policy) = false;
            }
        }
        Ok(policy)
    }

    /// Reads the policy of the current user from [`REGISTRY_KEY`].
    #[cfg(windows)]
    pub fn read_current_user() -> io::Result<Self> {
        Self::from_values(&mut read_dword)
    }

    /// Turns off in `channels` every redirection the policy forbids.
    pub fn apply(&self, channels: &mut ChannelConfig) {
        #[cfg(feature = "clipboard")]
        if !self.clipboard {
            channels.clipboard = crate::config::ClipboardType::Disable;
        }
        #[cfg(feature = "rdpdr")]
        {
            if !self.printers {
                channels.rdpdr.printers = false;
                // Easy Print opens its own channel for the printers it redirects.
                #[cfg(feature = "easy-print")]
                {
                    channels.easy_print = false;
                }
            }
            // An embedder's RDPDR backend factory can supply drives without this selection; `allows_drives` covers
            // those when the connection is built.
            if !self.drives {
                channels.rdpdr.drives = crate::config::DriveRedirection::default();
            }
            #[cfg(feature = "smartcard")]
            if !self.smart_card {
                channels.rdpdr.smartcard = false;
            }
            if !self.com_ports {
                channels.rdpdr.ports = false;
            }
        }
        #[cfg(feature = "sound")]
        if !self.microphone {
            channels.audio_capture = false;
        }
        #[cfg(feature = "location")]
        if !self.location {
            channels.location = false;
        }
        #[cfg(feature = "camera")]
        if !self.camera {
            channels.cameras = crate::camera::CameraConfig::default();
        }
        #[cfg(feature = "usb")]
        if !self.usb {
            channels.usb = None;
        }

        // A class whose redirection is compiled out has nothing to turn off.
        let _ = channels;
    }
}

/// Whether `channels` describe a launch the redirection policy applies to: a Windows 365 Switch launch.
fn is_switch_launch(channels: &ChannelConfig) -> bool {
    channels
        .cloud_pc_launch_mode
        .is_some_and(CloudPcLaunchMode::applies_redirection_policy)
}

/// Applies the policy to a Windows 365 Switch launch, which `channels.cloud_pc_launch_mode` marks, and returns the
/// policy it applied.
///
/// `channels.cloud_pc_policy` supplies the policy; without one, it is read from the registry on Windows, and every
/// redirection is allowed elsewhere. Any other launch applies no policy.
pub(crate) fn enforce(channels: &mut ChannelConfig) -> io::Result<Option<CloudPcRedirectionPolicy>> {
    if !is_switch_launch(channels) {
        if channels.cloud_pc_policy.is_some() {
            debug!("The Windows 365 redirection policy applies only to a Switch launch; ignoring it");
        }
        return Ok(None);
    }
    let policy = match channels.cloud_pc_policy {
        Some(policy) => policy,
        #[cfg(windows)]
        None => CloudPcRedirectionPolicy::read_current_user()?,
        #[cfg(not(windows))]
        None => return Ok(None),
    };
    policy.apply(channels);
    Ok(Some(policy))
}

/// Whether the policy of a Windows 365 Switch launch allows drive redirection, including drives an RDPDR backend
/// factory supplies or connects later, which [`CloudPcRedirectionPolicy::apply`] cannot remove from the
/// configuration.
///
/// `applied` is the policy [`enforce`] returned, `None` when it applied none.
#[cfg(feature = "rdpdr")]
pub(crate) fn allows_drives(applied: Option<CloudPcRedirectionPolicy>) -> bool {
    applied.is_none_or(|policy| policy.drives)
}

// UNTESTED: the `RegGetValueW` call; the tests supply the values, since writing the current user's CloudPCSettings
// key would change the machine that runs them. `dword_from_status` maps its result.
#[cfg(windows)]
fn read_dword(name: &str) -> io::Result<Option<u32>> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::HSTRING;

    let subkey = HSTRING::from(REGISTRY_KEY);
    let value = HSTRING::from(name);
    let mut data = 0u32;
    let mut size: u32 = 4 /* REG_DWORD */;
    // SAFETY: the key and value names are null-terminated, and `data` holds the `size` bytes the call may write.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &subkey,
            &value,
            RRF_RT_REG_DWORD,
            None,
            Some(core::ptr::from_mut(&mut data).cast()),
            Some(&mut size),
        )
    };
    dword_from_status(name, status, data)
}

/// Maps the result of reading the `REG_DWORD` value `name`: a missing value or key allows, and any other error fails.
#[cfg(windows)]
fn dword_from_status(
    name: &str,
    status: windows::Win32::Foundation::WIN32_ERROR,
    data: u32,
) -> io::Result<Option<u32>> {
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;

    // A missing key reports ERROR_FILE_NOT_FOUND as well.
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    status
        .ok()
        .map_err(|e| io::Error::other(format!("failed to read {REGISTRY_KEY}\\{name}: {e}")))?;
    Ok(Some(data))
}

/// Maps a registry status and value as reading a policy value does, for the test suite.
#[cfg(all(windows, feature = "__test"))]
#[doc(hidden)]
pub fn __test_dword_from_status(status: u32, data: u32) -> io::Result<Option<u32>> {
    dword_from_status(
        "AllowClipboardRedirection",
        windows::Win32::Foundation::WIN32_ERROR(status),
        data,
    )
}
