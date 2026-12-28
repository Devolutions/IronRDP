mod target_addr;
use std::path::PathBuf;

use ironrdp_propertyset::PropertySet;
pub use target_addr::{ParseTargetAddrError, TargetAddr, TargetHost};

/// Property keys whose values are secrets and must never be surfaced verbatim.
///
/// Matching is case-insensitive, so a single lowercase entry covers casing variants such as
/// `GatewayPassword`/`gatewaypassword` and `ClearTextPassword`/`cleartextpassword`.
const SECRET_KEYS: &[&str] = &[
    "cleartextpassword",           // plaintext RDP account password
    "gatewaypassword",             // RD gateway password (both casings)
    "ironrdp_rdcleanpathtoken",    // RDCleanPath authentication token
    "ironrdp_avd_gateway_token",   // AVD orchestration gateway bearer token
    "ironrdp_avd_sso_logon_token", // AVD orchestration SSO logon token
];

/// Returns `true` when `key` names a property whose value is a secret (password or token).
///
/// Consumers that expose property sets to untrusted readers (logs, IPC responses, dumps) should
/// redact the value of any key for which this returns `true`. The comparison is case-insensitive.
pub fn is_secret_key(key: &str) -> bool {
    SECRET_KEYS.iter().any(|secret| key.eq_ignore_ascii_case(secret))
}

/// Error returned when the `server port` property value is outside the valid port range (1–65535).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidServerPort;

impl core::fmt::Display for InvalidServerPort {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("server port value is out of the valid port range (1-65535)")
    }
}

impl core::error::Error for InvalidServerPort {}

/// Error returned when a desktop dimension or scale factor property value is out of range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidDesktopSize;

impl core::fmt::Display for InvalidDesktopSize {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("desktop size property value is out of range")
    }
}

impl core::error::Error for InvalidDesktopSize {}

/// Experimental Remote Credential Guard policy (`ironrdp_remote_guard`).
///
/// Every enabled mode requires Kerberos for the initial logon and prohibits password delegation.
/// The mode selects which authentication packages the remote session may redirect afterwards,
/// mirroring the CredSSP package selection: `Negotiate` leaves both Kerberos and NTLMv2 available
/// and the remote side picks per connection, while `Kerberos` and `Ntlm` restrict redirection to
/// one package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteGuardMode {
    /// Use ordinary RDP authentication.
    #[default]
    Disabled,
    /// Redirect both Kerberos and NTLMv2 operations (CredSSP `Negotiate` equivalent).
    Negotiate,
    /// Redirect NTLMv2 operations only; Kerberos still performs the mandatory initial logon.
    Ntlm,
    /// Redirect Kerberos operations only.
    Kerberos,
}

impl RemoteGuardMode {
    /// Whether Remote Credential Guard is required.
    pub fn is_enabled(self) -> bool {
        self != Self::Disabled
    }
}

/// Invalid `ironrdp_remote_guard` property type or value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidRemoteGuardMode;

impl core::fmt::Display for InvalidRemoteGuardMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ironrdp_remote_guard must be 0-3 or one of: disabled, negotiate, ntlm, kerberos")
    }
}

impl core::error::Error for InvalidRemoteGuardMode {}

/// Controls whether and how an RD Gateway server is used.
///
/// Corresponds to the `gatewayusagemethod` `.rdp` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i64)]
pub enum GatewayUsageMethod {
    /// Do not use an RD Gateway server.
    ///
    /// RDC UI: "Bypass RD Gateway server for local addresses" is cleared.
    Direct = 0,

    /// Always use the RD Gateway server.
    ///
    /// RDC UI: bypass-local is cleared.
    UseAlways = 1,

    /// Use an RD Gateway server if a direct connection cannot be made.
    ///
    /// Windows semantics are "try direct, use gateway if direct fails".
    ///
    /// IronRDP implements that two-step fallback when a gateway hostname and
    /// credentials are configured: the client attempts a direct RDP connection
    /// first, then opens an MS-TSGU tunnel on failure.
    ///
    /// RDC UI: bypass-local is selected.
    #[default]
    Detect = 2,

    /// Use the default RD Gateway settings.
    UseDefaultSettings = 3,

    /// Do not use an RD Gateway server.
    ///
    /// RDC UI: bypass-local is selected.
    DirectBypassLocal = 4,
}

impl GatewayUsageMethod {
    /// Returns `true` when the file explicitly requires routing through a gateway server.
    ///
    /// This is only true for `gatewayusagemethod:i:1`.
    /// `Detect` / value 2 may use a gateway, but does not require one.
    /// `UseDefaultSettings` / value 3 delegates the decision to client/default policy.
    pub fn is_gateway_required(self) -> bool {
        matches!(self, Self::UseAlways)
    }

    /// Returns `true` when this mode may result in gateway usage.
    ///
    /// This includes explicit gateway use, detect/on-demand gateway use,
    /// and default settings, because defaults or policy may require a gateway.
    pub fn may_use_gateway(self) -> bool {
        matches!(self, Self::UseAlways | Self::Detect | Self::UseDefaultSettings)
    }

    /// Returns the raw integer value for writing to a `.rdp` property set.
    #[expect(
        clippy::as_conversions,
        reason = "the enum is #[repr(i64)] with explicit discriminants"
    )]
    pub fn as_i64(self) -> i64 {
        self as i64
    }
}

impl TryFrom<i64> for GatewayUsageMethod {
    type Error = UnknownGatewayUsageMethod;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Direct),
            1 => Ok(Self::UseAlways),
            2 => Ok(Self::Detect),
            3 => Ok(Self::UseDefaultSettings),
            4 => Ok(Self::DirectBypassLocal),
            _ => Err(UnknownGatewayUsageMethod(value)),
        }
    }
}

/// Error returned when a `gatewayusagemethod` value is not a recognized variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownGatewayUsageMethod(pub i64);

impl core::fmt::Display for UnknownGatewayUsageMethod {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "unknown gatewayusagemethod value: {}", self.0)
    }
}

impl core::error::Error for UnknownGatewayUsageMethod {}

/// Controls which credentials are used to authenticate to the RD Gateway.
///
/// Corresponds to the `gatewaycredentialssource` `.rdp` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum GatewayCredentialsSource {
    /// 0: Use the same credentials as the RDP server (pass-through / NTLM).
    UseServerCredentials = 0,
    /// 1: Use the gateway-specific user credentials.
    UseUserCredentials = 1,
    /// 2: Use credentials stored in a profile.
    UseProfile = 2,
    /// 3: Prompt the user for gateway credentials.
    Prompt = 3,
    /// 4: Use a smart card.
    SmartCard = 4,
    /// 5: Use the logged-on user's credentials.
    UseLogonCredentials = 5,
}

impl TryFrom<i64> for GatewayCredentialsSource {
    type Error = UnknownGatewayCredentialsSource;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::UseServerCredentials),
            1 => Ok(Self::UseUserCredentials),
            2 => Ok(Self::UseProfile),
            3 => Ok(Self::Prompt),
            4 => Ok(Self::SmartCard),
            5 => Ok(Self::UseLogonCredentials),
            _ => Err(UnknownGatewayCredentialsSource(value)),
        }
    }
}

impl GatewayCredentialsSource {
    /// Returns the raw integer value for writing to a `.rdp` property set.
    #[expect(
        clippy::as_conversions,
        reason = "the enum is #[repr(i64)] with explicit discriminants"
    )]
    pub fn as_i64(self) -> i64 {
        self as i64
    }
}

/// Error returned when a `gatewaycredentialssource` value is not a recognized variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownGatewayCredentialsSource(pub i64);

impl core::fmt::Display for UnknownGatewayCredentialsSource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "unknown gatewaycredentialssource value: {}", self.0)
    }
}

impl core::error::Error for UnknownGatewayCredentialsSource {}

/// Controls where audio is played during a remote session.
///
/// Corresponds to the `audiomode` `.rdp` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum AudioMode {
    /// 0: Redirect audio to the local (client) machine.
    RedirectToClient = 0,
    /// 1: Play audio on the remote computer.
    PlayOnServer = 1,
    /// 2: Do not play audio.
    Disabled = 2,
}

impl TryFrom<i64> for AudioMode {
    type Error = UnknownAudioMode;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::RedirectToClient),
            1 => Ok(Self::PlayOnServer),
            2 => Ok(Self::Disabled),
            _ => Err(UnknownAudioMode(value)),
        }
    }
}

impl AudioMode {
    /// Returns the raw integer value for writing to a `.rdp` property set.
    #[expect(
        clippy::as_conversions,
        reason = "the enum is #[repr(i64)] with explicit discriminants"
    )]
    pub fn as_i64(self) -> i64 {
        self as i64
    }
}

/// Error returned when an `audiomode` value is not a recognized variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownAudioMode(pub i64);

impl core::fmt::Display for UnknownAudioMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "unknown audiomode value: {}", self.0)
    }
}

impl core::error::Error for UnknownAudioMode {}

/// Controls whether the client captures microphone audio for the remote session.
///
/// Corresponds to the `audiocapturemode` `.rdp` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum AudioCaptureMode {
    /// 0: Do not capture audio from the client.
    Disabled = 0,
    /// 1: Capture audio from the client and redirect it to the server.
    CaptureFromClient = 1,
}

impl TryFrom<i64> for AudioCaptureMode {
    type Error = UnknownAudioCaptureMode;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Disabled),
            1 => Ok(Self::CaptureFromClient),
            _ => Err(UnknownAudioCaptureMode(value)),
        }
    }
}

impl AudioCaptureMode {
    /// Returns the raw integer value for writing to a `.rdp` property set.
    #[expect(
        clippy::as_conversions,
        reason = "the enum is #[repr(i64)] with explicit discriminants"
    )]
    pub fn as_i64(self) -> i64 {
        self as i64
    }
}

/// Error returned when an `audiocapturemode` value is not a recognized variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownAudioCaptureMode(pub i64);

impl core::fmt::Display for UnknownAudioCaptureMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "unknown audiocapturemode value: {}", self.0)
    }
}

impl core::error::Error for UnknownAudioCaptureMode {}

/// Name-to-pipe mapping for a single DVC proxy channel.
#[derive(Clone, Debug)]
pub struct DvcPipeProxy {
    pub channel_name: String,
    pub pipe_name: String,
}

/// Error returned when a DVC pipe proxy spec is missing the `=` delimiter between the channel
/// name and the pipe name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DvcPipeSpecMissingDelimiter;

impl core::fmt::Display for DvcPipeSpecMissingDelimiter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DVC pipe proxy spec is missing the '=' delimiter")
    }
}

impl core::error::Error for DvcPipeSpecMissingDelimiter {}

/// Local drives selected for redirection.
///
/// Corresponds to the `drivestoredirect` `.rdp` property, using the mstsc syntax: entries are
/// separated by `;`, `*` selects every drive (including drives connected later), `DynamicDrives`
/// selects drives connected later, and `C:\` (or `C:`, `C`) selects one drive letter.
/// Unrecognized entries, such as FreeRDP-specific paths, are ignored; see
/// [`Self::unrecognized_entries`].
///
/// Selecting every drive implies dynamic drives, because `*` cannot express one without the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DriveRedirection {
    /// INVARIANT: only the low 26 bits are used; bit `n` selects the letter `'A' + n`.
    letters: u32,
    all: bool,
    dynamic: bool,
}

impl DriveRedirection {
    const DYNAMIC_DRIVES: &str = "DynamicDrives";

    /// Selects every local drive, including drives connected later (`*`).
    pub fn all() -> Self {
        Self {
            letters: 0,
            all: true,
            dynamic: true,
        }
    }

    /// Parses a `drivestoredirect` value.
    pub fn parse(value: &str) -> Self {
        let mut selection = Self::default();
        for (_, entry) in Self::entries(value) {
            match entry {
                Some(DriveEntry::All) => {
                    selection.all = true;
                    selection.dynamic = true;
                }
                Some(DriveEntry::Dynamic) => selection.dynamic = true,
                Some(DriveEntry::Letter(index)) => selection.letters |= 1 << index,
                None => {}
            }
        }
        if selection.all {
            // `*` already selects every letter.
            selection.letters = 0;
        }
        selection
    }

    /// Returns the entries of a `drivestoredirect` value that [`Self::parse`] ignores, so callers
    /// can report them.
    pub fn unrecognized_entries(value: &str) -> impl Iterator<Item = &str> {
        Self::entries(value).filter_map(|(text, entry)| entry.is_none().then_some(text))
    }

    /// Splits a `drivestoredirect` value into its nonempty entries and their meaning.
    fn entries(value: &str) -> impl Iterator<Item = (&str, Option<DriveEntry>)> {
        value
            .split(';')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let kind = if entry == "*" {
                    Some(DriveEntry::All)
                } else if entry.eq_ignore_ascii_case(Self::DYNAMIC_DRIVES) {
                    Some(DriveEntry::Dynamic)
                } else {
                    drive_letter_index(entry).map(DriveEntry::Letter)
                };
                (entry, kind)
            })
    }

    /// Returns this selection with drives connected later enabled or disabled.
    ///
    /// Has no effect on a selection of every drive.
    #[must_use]
    pub fn with_dynamic(mut self, enabled: bool) -> Self {
        self.dynamic = enabled || self.all;
        self
    }

    /// Whether every local drive is selected.
    pub fn redirects_all(&self) -> bool {
        self.all
    }

    /// Whether drives connected during the session are selected.
    pub fn redirects_dynamic(&self) -> bool {
        self.dynamic
    }

    /// Returns the uppercase drive letters selected explicitly, in alphabetical order.
    pub fn letters(&self) -> impl Iterator<Item = char> + '_ {
        (b'A'..=b'Z')
            .zip(0u32..)
            .filter(|(_, index)| self.letters & (1 << index) != 0)
            .map(|(letter, _)| char::from(letter))
    }

    /// Whether no drive is selected.
    pub fn is_empty(&self) -> bool {
        self.letters == 0 && !self.all && !self.dynamic
    }
}

impl core::fmt::Display for DriveRedirection {
    /// Formats the selection as a `drivestoredirect` value.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.all {
            return f.write_str("*");
        }

        let mut separator = "";
        for letter in self.letters() {
            write!(f, "{separator}{letter}:\\")?;
            separator = ";";
        }
        if self.dynamic {
            write!(f, "{separator}{}", Self::DYNAMIC_DRIVES)?;
        }
        Ok(())
    }
}

/// A recognized `drivestoredirect` entry.
#[derive(Clone, Copy)]
enum DriveEntry {
    /// `*`
    All,
    /// `DynamicDrives`
    Dynamic,
    /// A drive letter, as its bit index.
    Letter(u32),
}

/// Returns the bit index of a `C`, `C:`, `C:\` or `C:/` drive entry.
fn drive_letter_index(entry: &str) -> Option<u32> {
    match entry.as_bytes() {
        [letter] | [letter, b':'] | [letter, b':', b'\\' | b'/'] if letter.is_ascii_alphabetic() => {
            Some(u32::from(letter.to_ascii_uppercase() - b'A'))
        }
        _ => None,
    }
}

/// Typed accessors for the RDP properties IronRDP understands.
///
/// Every property is exposed as a triplet of methods sharing the same underlying key: a getter
/// returning the parsed value (if present and valid), a `set_*` mutator writing it, and a `clear_*`
/// mutator removing it.
///
/// Methods are grouped into three sections:
///
/// - **Microsoft standard keys** — keys defined by the `.rdp` file format and Microsoft tooling.
/// - **IronRDP extensions** — IronRDP-specific keys, prefixed with `ironrdp_` to avoid colliding
///   with Microsoft keys.
/// - **Multi-key helpers** — convenience mutators acting on several related keys at once.
///
/// Within each section, properties are ordered alphabetically by their getter name.
pub trait PropertySetExt {
    // ── Microsoft standard keys ───────────────────────────────────────────────

    /// Alternate target server address (`alternate full address`).
    fn alternate_full_address(&self) -> Result<Option<TargetAddr>, ParseTargetAddrError>;
    /// Sets the `alternate full address` property.
    fn set_alternate_full_address(&mut self, value: &TargetAddr);
    /// Removes the `alternate full address` property.
    fn clear_alternate_full_address(&mut self);

    /// Alternate shell to launch on the server instead of the desktop (`alternate shell`).
    fn alternate_shell(&self) -> Option<&str>;
    /// Sets the `alternate shell` property.
    fn set_alternate_shell(&mut self, value: impl Into<String>);
    /// Removes the `alternate shell` property.
    fn clear_alternate_shell(&mut self);

    /// Whether the `.rdp` file requests RemoteApp mode (`remoteapplicationmode`).
    fn remote_application_mode(&self) -> Option<bool>;
    /// Sets the `remoteapplicationmode` property.
    fn set_remote_application_mode(&mut self, value: bool);
    /// Removes the `remoteapplicationmode` property.
    fn clear_remote_application_mode(&mut self);

    /// Audio output redirection mode (`audiomode`).
    fn audio_mode(&self) -> Result<Option<AudioMode>, UnknownAudioMode>;
    /// Sets the `audiomode` property.
    fn set_audio_mode(&mut self, value: AudioMode);
    /// Removes the `audiomode` property.
    fn clear_audio_mode(&mut self);

    /// Audio input (microphone) capture mode (`audiocapturemode`).
    fn audio_capture_mode(&self) -> Result<Option<AudioCaptureMode>, UnknownAudioCaptureMode>;
    /// Sets the `audiocapturemode` property.
    fn set_audio_capture_mode(&mut self, value: AudioCaptureMode);
    /// Removes the `audiocapturemode` property.
    fn clear_audio_capture_mode(&mut self);

    /// Target RDP server password in clear text (`ClearTextPassword`).
    ///
    /// This is an MsRdpEx addition and a secret; use for testing only.
    fn clear_text_password(&self) -> Option<&str>;
    /// Sets the `ClearTextPassword` property.
    fn set_clear_text_password(&mut self, value: impl Into<String>);
    /// Removes the `ClearTextPassword` property.
    fn clear_clear_text_password(&mut self);

    /// Whether bulk compression is enabled (`compression`).
    fn compression(&self) -> Option<bool>;
    /// Sets the `compression` property.
    fn set_compression(&mut self, value: bool);
    /// Removes the `compression` property.
    fn clear_compression(&mut self);

    /// Requested desktop height in pixels (`desktopheight`).
    fn desktop_height(&self) -> Result<Option<u16>, InvalidDesktopSize>;
    /// Sets the `desktopheight` property.
    fn set_desktop_height(&mut self, value: u16);
    /// Removes the `desktopheight` property.
    fn clear_desktop_height(&mut self);

    /// Requested desktop scale factor as a percentage (`desktopscalefactor`).
    fn desktop_scale_factor(&self) -> Result<Option<u32>, InvalidDesktopSize>;
    /// Sets the `desktopscalefactor` property.
    fn set_desktop_scale_factor(&mut self, value: u32);
    /// Removes the `desktopscalefactor` property.
    fn clear_desktop_scale_factor(&mut self);

    /// Requested desktop width in pixels (`desktopwidth`).
    fn desktop_width(&self) -> Result<Option<u16>, InvalidDesktopSize>;
    /// Sets the `desktopwidth` property.
    fn set_desktop_width(&mut self, value: u16);
    /// Removes the `desktopwidth` property.
    fn clear_desktop_width(&mut self);

    /// Domain of the RDP account credentials (`domain`).
    fn domain(&self) -> Option<&str>;
    /// Sets the `domain` property.
    fn set_domain(&mut self, value: String);
    /// Removes the `domain` property.
    fn clear_domain(&mut self);

    /// Raw local drive selection (`drivestoredirect`); see [`DriveRedirection`] for the syntax.
    ///
    /// Prefer [`Self::drive_redirection`], which also honors the legacy `redirectdrives` key.
    fn drives_to_redirect(&self) -> Option<&str>;
    /// Sets the `drivestoredirect` property.
    fn set_drives_to_redirect(&mut self, value: impl Into<String>);
    /// Removes the `drivestoredirect` property.
    fn clear_drives_to_redirect(&mut self);

    /// Whether CredSSP/NLA support is enabled (`enablecredsspsupport`).
    fn enable_credssp_support(&self) -> Option<bool>;
    /// Sets the `enablecredsspsupport` property.
    fn set_enable_credssp_support(&mut self, enabled: bool);
    /// Removes the `enablecredsspsupport` property.
    fn clear_enable_credssp_support(&mut self);

    /// Experimental Remote Credential Guard policy (`ironrdp_remote_guard`).
    fn remote_guard_mode(&self) -> Result<Option<RemoteGuardMode>, InvalidRemoteGuardMode>;
    /// Sets `ironrdp_remote_guard`: 0 disables RCG, 1 negotiates Kerberos and NTLMv2, 2
    /// redirects NTLMv2 only, 3 redirects Kerberos only.
    fn set_remote_guard_mode(&mut self, mode: RemoteGuardMode);
    /// Removes the `ironrdp_remote_guard` property.
    fn clear_remote_guard_mode(&mut self);

    /// Whether Restricted Admin Mode is required (`ironrdp_restricted_admin`).
    ///
    /// When set, CredSSP authenticates the user but delegates no credentials, and the
    /// connection fails if the server does not support Restricted Admin Mode.
    fn restricted_admin(&self) -> Option<bool>;
    /// Sets the `ironrdp_restricted_admin` property.
    fn set_restricted_admin(&mut self, enabled: bool);
    /// Removes the `ironrdp_restricted_admin` property.
    fn clear_restricted_admin(&mut self);

    /// Target server address (`full address`).
    fn full_address(&self) -> Result<Option<TargetAddr>, ParseTargetAddrError>;
    /// Sets the `full address` property.
    fn set_full_address(&mut self, value: &TargetAddr);
    /// Removes the `full address` property.
    fn clear_full_address(&mut self);

    /// RD gateway credentials source (`gatewaycredentialssource`).
    fn gateway_credentials_source(&self) -> Result<Option<GatewayCredentialsSource>, UnknownGatewayCredentialsSource>;
    /// Sets the `gatewaycredentialssource` property.
    fn set_gateway_credentials_source(&mut self, value: GatewayCredentialsSource);
    /// Removes the `gatewaycredentialssource` property.
    fn clear_gateway_credentials_source(&mut self);

    /// RD gateway endpoint hostname (`gatewayhostname`).
    fn gateway_hostname(&self) -> Option<&str>;
    /// Sets the `gatewayhostname` property.
    fn set_gateway_hostname(&mut self, value: impl Into<String>);
    /// Removes the `gatewayhostname` property.
    fn clear_gateway_hostname(&mut self);

    /// RD gateway password (`GatewayPassword`; secret).
    ///
    /// Reads either the `GatewayPassword` or `gatewaypassword` casing.
    fn gateway_password(&self) -> Option<&str>;
    /// Sets the `GatewayPassword` property (and removes the `gatewaypassword` casing).
    fn set_gateway_password(&mut self, value: impl Into<String>);
    /// Removes the `GatewayPassword` property (both casings).
    fn clear_gateway_password(&mut self);

    /// RD gateway usage method (`gatewayusagemethod`).
    fn gateway_usage_method(&self) -> Result<Option<GatewayUsageMethod>, UnknownGatewayUsageMethod>;
    /// Sets the `gatewayusagemethod` property.
    fn set_gateway_usage_method(&mut self, value: GatewayUsageMethod);
    /// Removes the `gatewayusagemethod` property.
    fn clear_gateway_usage_method(&mut self);

    /// RD gateway username (`gatewayusername`).
    fn gateway_username(&self) -> Option<&str>;
    /// Sets the `gatewayusername` property.
    fn set_gateway_username(&mut self, value: impl Into<String>);
    /// Removes the `gatewayusername` property.
    fn clear_gateway_username(&mut self);

    /// Whether the connection uses a Hyper-V socket instead of TCP (`hvsocketenabled`).
    ///
    /// The `full address` is then the target VM ID, and [`Self::hvsocket_service_id`] selects the
    /// service inside the VM.
    fn hvsocket_enabled(&self) -> Option<bool>;
    /// Sets the `hvsocketenabled` property.
    fn set_hvsocket_enabled(&mut self, enabled: bool);
    /// Removes the `hvsocketenabled` property.
    fn clear_hvsocket_enabled(&mut self);

    /// Hyper-V socket service ID the client connects to inside the VM (`hvsocketserviceid`).
    fn hvsocket_service_id(&self) -> Option<&str>;
    /// Sets the `hvsocketserviceid` property.
    fn set_hvsocket_service_id(&mut self, value: impl Into<String>);
    /// Removes the `hvsocketserviceid` property.
    fn clear_hvsocket_service_id(&mut self);

    /// Kerberos KDC proxy name (`kdcproxyname`).
    fn kdc_proxy_name(&self) -> Option<&str>;
    /// Sets the `kdcproxyname` property.
    fn set_kdc_proxy_name(&mut self, value: impl Into<String>);
    /// Removes the `kdcproxyname` property.
    fn clear_kdc_proxy_name(&mut self);

    /// Kerberos KDC proxy URL (`kdcproxyurl`).
    ///
    /// Reads either the `kdcproxyurl` or `KDCProxyURL` casing.
    fn kdc_proxy_url(&self) -> Option<&str>;
    /// Sets the `kdcproxyurl` property (and removes the `KDCProxyURL` casing).
    fn set_kdc_proxy_url(&mut self, value: impl Into<String>);
    /// Removes the `kdcproxyurl` property (both casings).
    fn clear_kdc_proxy_url(&mut self);

    /// Whether clipboard redirection is requested (`redirectclipboard`).
    fn redirect_clipboard(&self) -> Option<bool>;
    /// Sets the `redirectclipboard` property.
    fn set_redirect_clipboard(&mut self, value: bool);
    /// Removes the `redirectclipboard` property.
    fn clear_redirect_clipboard(&mut self);

    /// Whether every local drive is redirected (`redirectdrives`, legacy).
    ///
    /// Prefer [`Self::drive_redirection`], which gives `drivestoredirect` precedence.
    fn redirect_drives(&self) -> Option<bool>;
    /// Sets the `redirectdrives` property.
    fn set_redirect_drives(&mut self, value: bool);
    /// Removes the `redirectdrives` property.
    fn clear_redirect_drives(&mut self);

    /// Whether WebAuthn redirection is requested (`redirectwebauthn`).
    fn redirect_webauthn(&self) -> Option<bool>;
    /// Sets the `redirectwebauthn` property.
    fn set_redirect_webauthn(&mut self, value: bool);
    /// Removes the `redirectwebauthn` property.
    fn clear_redirect_webauthn(&mut self);

    /// Whether web sign-in redirection is requested (`redirectwebsignin`).
    ///
    /// Web sign-in redirection lets the session host ask for an interactive Microsoft Entra sign-in during the session.
    fn redirect_web_sign_in(&self) -> Option<bool>;
    /// Sets the `redirectwebsignin` property.
    fn set_redirect_web_sign_in(&mut self, value: bool);
    /// Removes the `redirectwebsignin` property.
    fn clear_redirect_web_sign_in(&mut self);

    /// Whether printer redirection is requested (`redirectprinters`).
    fn redirect_printers(&self) -> Option<bool>;
    /// Sets the `redirectprinters` property.
    fn set_redirect_printers(&mut self, value: bool);
    /// Removes the `redirectprinters` property.
    fn clear_redirect_printers(&mut self);

    /// Whether serial and parallel port redirection is requested (`redirectcomports`).
    fn redirect_com_ports(&self) -> Option<bool>;
    /// Sets the `redirectcomports` property.
    fn set_redirect_com_ports(&mut self, value: bool);
    /// Removes the `redirectcomports` property.
    fn clear_redirect_com_ports(&mut self);

    /// RemoteApp application name (`remoteapplicationname`).
    fn remote_application_name(&self) -> Option<&str>;
    /// Sets the `remoteapplicationname` property.
    fn set_remote_application_name(&mut self, value: impl Into<String>);
    /// Removes the `remoteapplicationname` property.
    fn clear_remote_application_name(&mut self);

    /// RemoteApp executable path or alias (`remoteapplicationprogram`).
    fn remote_application_program(&self) -> Option<&str>;
    /// Sets the `remoteapplicationprogram` property.
    fn set_remote_application_program(&mut self, value: impl Into<String>);
    /// Removes the `remoteapplicationprogram` property.
    fn clear_remote_application_program(&mut self);

    /// Target server port (`server port`).
    fn server_port(&self) -> Result<Option<u16>, InvalidServerPort>;
    /// Sets the `server port` property.
    fn set_server_port(&mut self, value: u16);
    /// Removes the `server port` property.
    fn clear_server_port(&mut self);

    /// Working directory for the alternate shell (`shell working directory`).
    fn shell_working_directory(&self) -> Option<&str>;
    /// Sets the `shell working directory` property.
    fn set_shell_working_directory(&mut self, value: impl Into<String>);
    /// Removes the `shell working directory` property.
    fn clear_shell_working_directory(&mut self);

    /// USB devices to redirect over MS-RDPEUSB (`usbdevicestoredirect`).
    ///
    /// A semicolon-separated list of `*`, device instance IDs such as `USB\VID_045E&PID_0040\...`,
    /// device setup class GUIDs, and `-` prefixed exclusions.
    fn usb_devices_to_redirect(&self) -> Option<&str>;
    /// Sets the `usbdevicestoredirect` property.
    fn set_usb_devices_to_redirect(&mut self, value: impl Into<String>);
    /// Removes the `usbdevicestoredirect` property.
    fn clear_usb_devices_to_redirect(&mut self);

    /// Username of the RDP account credentials (`username`).
    fn username(&self) -> Option<&str>;
    /// Sets the `username` property.
    fn set_username(&mut self, value: impl Into<String>);
    /// Removes the `username` property.
    fn clear_username(&mut self);

    /// Object directory of the shared memory sections WSLg presents RemoteApp windows from
    /// (`wslgsharedmemorypath`), e.g. `WSL\{VMId}\wslg`.
    fn wslg_shared_memory_path(&self) -> Option<&str>;
    /// Sets the `wslgsharedmemorypath` property.
    fn set_wslg_shared_memory_path(&mut self, value: impl Into<String>);
    /// Removes the `wslgsharedmemorypath` property.
    fn clear_wslg_shared_memory_path(&mut self);

    // ── IronRDP extensions ────────────────────────────────────────────────────

    /// Automatically log on by passing the `INFO_AUTOLOGON` flag (`ironrdp_autologon`).
    fn autologon(&self) -> Option<bool>;
    /// Sets the `ironrdp_autologon` property.
    fn set_autologon(&mut self, enabled: bool);
    /// Removes the `ironrdp_autologon` property.
    fn clear_autologon(&mut self);

    /// Color depth in bits per pixel, e.g. 16 or 32 (`ironrdp_colordepth`).
    fn color_depth(&self) -> Option<u32>;
    /// Sets the `ironrdp_colordepth` property.
    fn set_color_depth(&mut self, depth: u32);
    /// Removes the `ironrdp_colordepth` property.
    fn clear_color_depth(&mut self);

    /// Bulk compression level: 0=K8, 1=K64, 2=Rdp6, 3=Rdp61 (`ironrdp_compressionlevel`).
    fn compression_level(&self) -> Option<u32>;
    /// Sets the `ironrdp_compressionlevel` property.
    fn set_compression_level(&mut self, level: u32);
    /// Removes the `ironrdp_compressionlevel` property.
    fn clear_compression_level(&mut self);

    /// DVC pipe proxy specifications (`ironrdp_dvcpipeproxy`).
    ///
    /// The underlying value is a comma-separated list of `<name>=<pipe>` entries.
    fn dvc_pipe_proxies(&self) -> impl Iterator<Item = Result<DvcPipeProxy, DvcPipeSpecMissingDelimiter>>;
    /// Sets the `ironrdp_dvcpipeproxy` property from an iterator of specifications.
    fn set_dvc_pipe_proxies<T>(&mut self, specs: T)
    where
        T: IntoIterator<Item = DvcPipeProxy>;
    /// Removes the `ironrdp_dvcpipeproxy` property.
    fn clear_dvc_pipe_proxies(&mut self);

    /// DVC client plugin DLL paths, comma-separated; Windows only (`ironrdp_dvcplugin`).
    fn dvc_plugins(&self) -> impl Iterator<Item = PathBuf>;
    /// Sets the `ironrdp_dvcplugin` property from an iterator of paths.
    fn set_dvc_plugins<'a, T>(&mut self, paths: T)
    where
        T: IntoIterator<Item = &'a std::path::Path>;
    /// Removes the `ironrdp_dvcplugin` property.
    fn clear_dvc_plugins(&mut self);

    /// Client add-ins to load by name, comma-separated, as `mstsc /plugin:NAME` and
    /// `msrdc /plugin:NAME` take them: each names a subkey of the `OptionalAddIns` registry key
    /// whose `Name` value is the DLL path; Windows only (`ironrdp_optionaladdin`).
    fn optional_addins(&self) -> impl Iterator<Item = &str>;
    /// Sets the `ironrdp_optionaladdin` property from add-in names.
    fn set_optional_addins<'a, T>(&mut self, names: T)
    where
        T: IntoIterator<Item = &'a str>;
    /// Removes the `ironrdp_optionaladdin` property.
    fn clear_optional_addins(&mut self);

    /// Compose text with the local input method in RemoteApp windows and send it as Unicode
    /// input, for servers without an input method of their own (`ironrdp_localime`).
    fn local_ime(&self) -> Option<bool>;
    /// Sets the `ironrdp_localime` property.
    fn set_local_ime(&mut self, enabled: bool);
    /// Removes the `ironrdp_localime` property.
    fn clear_local_ime(&mut self);

    /// Enable the QOI bitmap codec (`ironrdp_qoi`).
    fn enable_qoi(&self) -> Option<bool>;
    /// Sets the `ironrdp_qoi` property.
    fn set_enable_qoi(&mut self, enabled: bool);
    /// Removes the `ironrdp_qoi` property.
    fn clear_enable_qoi(&mut self);

    /// Enable the QOIZ bitmap codec (`ironrdp_qoiz`).
    fn enable_qoiz(&self) -> Option<bool>;
    /// Sets the `ironrdp_qoiz` property.
    fn set_enable_qoiz(&mut self, enabled: bool);
    /// Removes the `ironrdp_qoiz` property.
    fn clear_enable_qoiz(&mut self);

    /// Enable RDPDR device redirection (`ironrdp_rdpdr`).
    fn enable_rdpdr(&self) -> Option<bool>;
    /// Sets the `ironrdp_rdpdr` property.
    fn set_enable_rdpdr(&mut self, enabled: bool);
    /// Removes the `ironrdp_rdpdr` property.
    fn clear_enable_rdpdr(&mut self);

    /// Enable smart-card redirection within RDPDR (`ironrdp_smartcard`).
    fn enable_smartcard(&self) -> Option<bool>;
    /// Sets the `ironrdp_smartcard` property.
    fn set_enable_smartcard(&mut self, enabled: bool);
    /// Removes the `ironrdp_smartcard` property.
    fn clear_enable_smartcard(&mut self);

    /// Enable TLS + graphical login; default enabled (`ironrdp_tls`).
    fn enable_tls(&self) -> Option<bool>;
    /// Sets the `ironrdp_tls` property.
    fn set_enable_tls(&mut self, enabled: bool);
    /// Removes the `ironrdp_tls` property.
    fn clear_enable_tls(&mut self);

    /// Idle anti-lock fake events interval in minutes (`ironrdp_fakeeventsinterval`).
    fn fake_events_interval(&self) -> Option<u32>;
    /// Sets the `ironrdp_fakeeventsinterval` property.
    fn set_fake_events_interval(&mut self, minutes: u32);
    /// Removes the `ironrdp_fakeeventsinterval` property.
    fn clear_fake_events_interval(&mut self);

    /// RDCleanPath authentication token; secret (`ironrdp_rdcleanpathtoken`).
    fn rdcleanpath_token(&self) -> Option<&str>;
    /// Sets the `ironrdp_rdcleanpathtoken` property.
    fn set_rdcleanpath_token(&mut self, value: impl Into<String>);
    /// Removes the `ironrdp_rdcleanpathtoken` property.
    fn clear_rdcleanpath_token(&mut self);

    /// RDCleanPath proxy URL (`ironrdp_rdcleanpathurl`).
    fn rdcleanpath_url(&self) -> Option<&str>;
    /// Sets the `ironrdp_rdcleanpathurl` property.
    fn set_rdcleanpath_url(&mut self, value: impl Into<String>);
    /// Removes the `ironrdp_rdcleanpathurl` property.
    fn clear_rdcleanpath_url(&mut self);

    /// Windows named-pipe RDP path (`ironrdp_named_pipe`), e.g. `\\.\pipe\{VMId}`.
    fn named_pipe(&self) -> Option<&str>;
    /// Sets the `ironrdp_named_pipe` property.
    fn set_named_pipe(&mut self, value: impl Into<String>);
    /// Removes the `ironrdp_named_pipe` property.
    fn clear_named_pipe(&mut self);

    /// Select the Hyper-V basic console instead of Enhanced Session mode (`ironrdp_vmconnect_basic`).
    fn vmconnect_basic(&self) -> Option<bool>;
    /// Sets the `ironrdp_vmconnect_basic` property.
    fn set_vmconnect_basic(&mut self, enabled: bool);
    /// Removes the `ironrdp_vmconnect_basic` property.
    fn clear_vmconnect_basic(&mut self);

    /// Use the caller's current Windows logon token for VMConnect host authentication (`ironrdp_vmconnect_current_user`).
    fn vmconnect_current_user(&self) -> Option<bool>;
    /// Sets the `ironrdp_vmconnect_current_user` property.
    fn set_vmconnect_current_user(&mut self, enabled: bool);
    /// Removes the `ironrdp_vmconnect_current_user` property.
    fn clear_vmconnect_current_user(&mut self);

    /// Hyper-V VM ID for a VMConnect session (`ironrdp_vmconnect`).
    fn vmconnect_id(&self) -> Option<&str>;
    /// Sets the `ironrdp_vmconnect` property.
    fn set_vmconnect_id(&mut self, value: impl Into<String>);
    /// Removes the `ironrdp_vmconnect` property.
    fn clear_vmconnect_id(&mut self);

    /// Windows Sandbox id used by agent tooling (`ironrdp_sandbox_id`).
    fn sandbox_id(&self) -> Option<&str>;
    /// Sets the `ironrdp_sandbox_id` property.
    fn set_sandbox_id(&mut self, value: impl Into<String>);
    /// Removes the `ironrdp_sandbox_id` property.
    fn clear_sandbox_id(&mut self);

    /// Render the server-side pointer; default enabled (`ironrdp_serverpointer`).
    fn server_pointer(&self) -> Option<bool>;
    /// Sets the `ironrdp_serverpointer` property.
    fn set_server_pointer(&mut self, enabled: bool);
    /// Removes the `ironrdp_serverpointer` property.
    fn clear_server_pointer(&mut self);

    /// Dump decoded bitmap updates as `frame_NNNN.bmp` files with `frame_meta.psv` (`dumpbitmapupdates`).
    fn dump_bitmap_updates(&self) -> Option<bool>;
    /// Sets the `dumpbitmapupdates` property.
    fn set_dump_bitmap_updates(&mut self, enabled: bool);
    /// Removes the `dumpbitmapupdates` property.
    fn clear_dump_bitmap_updates(&mut self);

    /// Output directory for recordings and bitmap dumps (`recordingpath`).
    fn recording_path(&self) -> Option<&str>;
    /// Sets the `recordingpath` property.
    fn set_recording_path(&mut self, value: impl Into<String>);
    /// Removes the `recordingpath` property.
    fn clear_recording_path(&mut self);

    /// Optional session subdirectory name under `recordingpath` (`recordingsessionid`).
    fn recording_session_id(&self) -> Option<&str>;
    /// Sets the `recordingsessionid` property.
    fn set_recording_session_id(&mut self, value: impl Into<String>);
    /// Removes the `recordingsessionid` property.
    fn clear_recording_session_id(&mut self);

    // ── Multi-key helpers ─────────────────────────────────────────────────────

    /// Removes every gateway-related key (`gatewayhostname`, `gatewayusagemethod`,
    /// `gatewayusername`, and both `GatewayPassword` casings).
    fn clear_gateway(&mut self);

    /// Local drive selection resolved from `drivestoredirect` and the legacy `redirectdrives`.
    ///
    /// An explicit `redirectdrives:i:0` disables drive redirection, so clearing the legacy flag
    /// cannot leave a stale `drivestoredirect` list exposed. Otherwise a nonempty
    /// `drivestoredirect` takes precedence, and `redirectdrives:i:1` alone selects every drive, as
    /// in FreeRDP. Returns `None` when neither key is present.
    fn drive_redirection(&self) -> Option<DriveRedirection>;
    /// Writes `drivestoredirect` and `redirectdrives` from a drive selection.
    fn set_drive_redirection(&mut self, value: DriveRedirection);

    /// Removes every RDCleanPath-related key (`ironrdp_rdcleanpathurl` and
    /// `ironrdp_rdcleanpathtoken`).
    fn clear_rdcleanpath(&mut self);
}

impl PropertySetExt for PropertySet {
    // ── Microsoft standard keys ───────────────────────────────────────────────

    fn alternate_full_address(&self) -> Result<Option<TargetAddr>, ParseTargetAddrError> {
        self.get::<&str>("alternate full address")
            .map(|s| s.parse())
            .transpose()
    }

    fn set_alternate_full_address(&mut self, value: &TargetAddr) {
        self.insert("alternate full address", value.to_string());
    }

    fn clear_alternate_full_address(&mut self) {
        self.remove("alternate full address");
    }

    fn alternate_shell(&self) -> Option<&str> {
        self.get::<&str>("alternate shell")
    }

    fn set_alternate_shell(&mut self, value: impl Into<String>) {
        self.insert("alternate shell", value.into());
    }

    fn clear_alternate_shell(&mut self) {
        self.remove("alternate shell");
    }

    fn remote_application_mode(&self) -> Option<bool> {
        self.get::<bool>("remoteapplicationmode")
    }

    fn set_remote_application_mode(&mut self, value: bool) {
        self.insert("remoteapplicationmode", value);
    }

    fn clear_remote_application_mode(&mut self) {
        self.remove("remoteapplicationmode");
    }

    fn audio_mode(&self) -> Result<Option<AudioMode>, UnknownAudioMode> {
        self.get::<i64>("audiomode").map(AudioMode::try_from).transpose()
    }

    fn set_audio_mode(&mut self, value: AudioMode) {
        self.insert("audiomode", value.as_i64());
    }

    fn clear_audio_mode(&mut self) {
        self.remove("audiomode");
    }

    fn audio_capture_mode(&self) -> Result<Option<AudioCaptureMode>, UnknownAudioCaptureMode> {
        self.get::<i64>("audiocapturemode")
            .map(AudioCaptureMode::try_from)
            .transpose()
    }

    fn set_audio_capture_mode(&mut self, value: AudioCaptureMode) {
        self.insert("audiocapturemode", value.as_i64());
    }

    fn clear_audio_capture_mode(&mut self) {
        self.remove("audiocapturemode");
    }

    fn clear_text_password(&self) -> Option<&str> {
        self.get::<&str>("ClearTextPassword")
    }

    fn set_clear_text_password(&mut self, value: impl Into<String>) {
        self.insert("ClearTextPassword", value.into());
    }

    fn clear_clear_text_password(&mut self) {
        self.remove("ClearTextPassword");
    }

    fn compression(&self) -> Option<bool> {
        self.get::<bool>("compression")
    }

    fn set_compression(&mut self, value: bool) {
        self.insert("compression", value);
    }

    fn clear_compression(&mut self) {
        self.remove("compression");
    }

    fn desktop_height(&self) -> Result<Option<u16>, InvalidDesktopSize> {
        self.get::<i64>("desktopheight")
            .map(|v| u16::try_from(v).map_err(|_| InvalidDesktopSize))
            .transpose()
    }

    fn set_desktop_height(&mut self, value: u16) {
        self.insert("desktopheight", value);
    }

    fn clear_desktop_height(&mut self) {
        self.remove("desktopheight");
    }

    fn desktop_scale_factor(&self) -> Result<Option<u32>, InvalidDesktopSize> {
        self.get::<i64>("desktopscalefactor")
            .map(|v| u32::try_from(v).map_err(|_| InvalidDesktopSize))
            .transpose()
    }

    fn set_desktop_scale_factor(&mut self, value: u32) {
        self.insert("desktopscalefactor", value);
    }

    fn clear_desktop_scale_factor(&mut self) {
        self.remove("desktopscalefactor");
    }

    fn desktop_width(&self) -> Result<Option<u16>, InvalidDesktopSize> {
        self.get::<i64>("desktopwidth")
            .map(|v| u16::try_from(v).map_err(|_| InvalidDesktopSize))
            .transpose()
    }

    fn set_desktop_width(&mut self, value: u16) {
        self.insert("desktopwidth", value);
    }

    fn clear_desktop_width(&mut self) {
        self.remove("desktopwidth");
    }

    fn domain(&self) -> Option<&str> {
        self.get::<&str>("domain")
    }

    fn set_domain(&mut self, value: String) {
        self.insert("domain", value);
    }

    fn clear_domain(&mut self) {
        self.remove("domain");
    }

    fn drives_to_redirect(&self) -> Option<&str> {
        self.get::<&str>("drivestoredirect")
    }

    fn set_drives_to_redirect(&mut self, value: impl Into<String>) {
        self.insert("drivestoredirect", value.into());
    }

    fn clear_drives_to_redirect(&mut self) {
        self.remove("drivestoredirect");
    }

    fn enable_credssp_support(&self) -> Option<bool> {
        self.get::<bool>("enablecredsspsupport")
    }

    fn set_enable_credssp_support(&mut self, enabled: bool) {
        self.insert("enablecredsspsupport", i64::from(enabled));
    }

    fn clear_enable_credssp_support(&mut self) {
        self.remove("enablecredsspsupport");
    }

    fn remote_guard_mode(&self) -> Result<Option<RemoteGuardMode>, InvalidRemoteGuardMode> {
        match (
            self.get::<i64>("ironrdp_remote_guard"),
            self.get::<&str>("ironrdp_remote_guard"),
        ) {
            (None, None) => Ok(None),
            (Some(0), _) => Ok(Some(RemoteGuardMode::Disabled)),
            (Some(1), _) => Ok(Some(RemoteGuardMode::Negotiate)),
            (Some(2), _) => Ok(Some(RemoteGuardMode::Ntlm)),
            (Some(3), _) => Ok(Some(RemoteGuardMode::Kerberos)),
            (None, Some(value)) if value.eq_ignore_ascii_case("disabled") => Ok(Some(RemoteGuardMode::Disabled)),
            (None, Some(value)) if value.eq_ignore_ascii_case("kerberos") => Ok(Some(RemoteGuardMode::Kerberos)),
            (None, Some(value)) if value.eq_ignore_ascii_case("ntlm") => Ok(Some(RemoteGuardMode::Ntlm)),
            (None, Some(value)) if value.eq_ignore_ascii_case("negotiate") => Ok(Some(RemoteGuardMode::Negotiate)),
            _ => Err(InvalidRemoteGuardMode),
        }
    }

    fn set_remote_guard_mode(&mut self, mode: RemoteGuardMode) {
        let value: i64 = match mode {
            RemoteGuardMode::Disabled => 0,
            RemoteGuardMode::Negotiate => 1,
            RemoteGuardMode::Ntlm => 2,
            RemoteGuardMode::Kerberos => 3,
        };
        self.insert("ironrdp_remote_guard", value);
    }

    fn clear_remote_guard_mode(&mut self) {
        self.remove("ironrdp_remote_guard");
    }

    fn restricted_admin(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_restricted_admin")
    }

    fn set_restricted_admin(&mut self, enabled: bool) {
        self.insert("ironrdp_restricted_admin", i64::from(enabled));
    }

    fn clear_restricted_admin(&mut self) {
        self.remove("ironrdp_restricted_admin");
    }

    fn full_address(&self) -> Result<Option<TargetAddr>, ParseTargetAddrError> {
        self.get::<&str>("full address").map(|s| s.parse()).transpose()
    }

    fn set_full_address(&mut self, value: &TargetAddr) {
        self.insert("full address", value.to_string());
    }

    fn clear_full_address(&mut self) {
        self.remove("full address");
    }

    fn gateway_credentials_source(&self) -> Result<Option<GatewayCredentialsSource>, UnknownGatewayCredentialsSource> {
        self.get::<i64>("gatewaycredentialssource")
            .map(GatewayCredentialsSource::try_from)
            .transpose()
    }

    fn set_gateway_credentials_source(&mut self, value: GatewayCredentialsSource) {
        self.insert("gatewaycredentialssource", value.as_i64());
    }

    fn clear_gateway_credentials_source(&mut self) {
        self.remove("gatewaycredentialssource");
    }

    fn gateway_hostname(&self) -> Option<&str> {
        self.get::<&str>("gatewayhostname")
    }

    fn set_gateway_hostname(&mut self, value: impl Into<String>) {
        self.insert("gatewayhostname", value.into());
    }

    fn clear_gateway_hostname(&mut self) {
        self.remove("gatewayhostname");
    }

    fn gateway_password(&self) -> Option<&str> {
        self.get::<&str>("GatewayPassword")
            .or_else(|| self.get::<&str>("gatewaypassword"))
    }

    fn set_gateway_password(&mut self, value: impl Into<String>) {
        self.insert("GatewayPassword", value.into());
        self.remove("gatewaypassword");
    }

    fn clear_gateway_password(&mut self) {
        self.remove("GatewayPassword");
        self.remove("gatewaypassword");
    }

    fn gateway_usage_method(&self) -> Result<Option<GatewayUsageMethod>, UnknownGatewayUsageMethod> {
        self.get::<i64>("gatewayusagemethod")
            .map(GatewayUsageMethod::try_from)
            .transpose()
    }

    fn set_gateway_usage_method(&mut self, value: GatewayUsageMethod) {
        self.insert("gatewayusagemethod", value.as_i64());
    }

    fn clear_gateway_usage_method(&mut self) {
        self.remove("gatewayusagemethod");
    }

    fn gateway_username(&self) -> Option<&str> {
        self.get::<&str>("gatewayusername")
    }

    fn set_gateway_username(&mut self, value: impl Into<String>) {
        self.insert("gatewayusername", value.into());
    }

    fn clear_gateway_username(&mut self) {
        self.remove("gatewayusername");
    }

    fn hvsocket_enabled(&self) -> Option<bool> {
        self.get::<bool>("hvsocketenabled")
    }

    fn set_hvsocket_enabled(&mut self, enabled: bool) {
        self.insert("hvsocketenabled", i64::from(enabled));
    }

    fn clear_hvsocket_enabled(&mut self) {
        self.remove("hvsocketenabled");
    }

    fn hvsocket_service_id(&self) -> Option<&str> {
        self.get::<&str>("hvsocketserviceid")
    }

    fn set_hvsocket_service_id(&mut self, value: impl Into<String>) {
        self.insert("hvsocketserviceid", value.into());
    }

    fn clear_hvsocket_service_id(&mut self) {
        self.remove("hvsocketserviceid");
    }

    fn kdc_proxy_name(&self) -> Option<&str> {
        self.get::<&str>("kdcproxyname")
    }

    fn set_kdc_proxy_name(&mut self, value: impl Into<String>) {
        self.insert("kdcproxyname", value.into());
    }

    fn clear_kdc_proxy_name(&mut self) {
        self.remove("kdcproxyname");
    }

    fn kdc_proxy_url(&self) -> Option<&str> {
        self.get::<&str>("kdcproxyurl")
            .or_else(|| self.get::<&str>("KDCProxyURL"))
    }

    fn set_kdc_proxy_url(&mut self, value: impl Into<String>) {
        self.insert("kdcproxyurl", value.into());
        self.remove("KDCProxyURL");
    }

    fn clear_kdc_proxy_url(&mut self) {
        self.remove("kdcproxyurl");
        self.remove("KDCProxyURL");
    }

    fn redirect_clipboard(&self) -> Option<bool> {
        self.get::<bool>("redirectclipboard")
    }

    fn set_redirect_clipboard(&mut self, value: bool) {
        self.insert("redirectclipboard", value);
    }

    fn clear_redirect_clipboard(&mut self) {
        self.remove("redirectclipboard");
    }

    fn redirect_drives(&self) -> Option<bool> {
        self.get::<bool>("redirectdrives")
    }

    fn set_redirect_drives(&mut self, value: bool) {
        self.insert("redirectdrives", value);
    }

    fn clear_redirect_drives(&mut self) {
        self.remove("redirectdrives");
    }

    fn redirect_webauthn(&self) -> Option<bool> {
        self.get::<bool>("redirectwebauthn")
    }

    fn set_redirect_webauthn(&mut self, value: bool) {
        self.insert("redirectwebauthn", value);
    }

    fn clear_redirect_webauthn(&mut self) {
        self.remove("redirectwebauthn");
    }

    fn redirect_web_sign_in(&self) -> Option<bool> {
        self.get::<bool>("redirectwebsignin")
    }

    fn set_redirect_web_sign_in(&mut self, value: bool) {
        self.insert("redirectwebsignin", value);
    }

    fn clear_redirect_web_sign_in(&mut self) {
        self.remove("redirectwebsignin");
    }

    fn redirect_printers(&self) -> Option<bool> {
        self.get::<bool>("redirectprinters")
    }

    fn set_redirect_printers(&mut self, value: bool) {
        self.insert("redirectprinters", value);
    }

    fn clear_redirect_printers(&mut self) {
        self.remove("redirectprinters");
    }

    fn redirect_com_ports(&self) -> Option<bool> {
        self.get::<bool>("redirectcomports")
    }

    fn set_redirect_com_ports(&mut self, value: bool) {
        self.insert("redirectcomports", value);
    }

    fn clear_redirect_com_ports(&mut self) {
        self.remove("redirectcomports");
    }

    fn remote_application_name(&self) -> Option<&str> {
        self.get::<&str>("remoteapplicationname")
    }

    fn set_remote_application_name(&mut self, value: impl Into<String>) {
        self.insert("remoteapplicationname", value.into());
    }

    fn clear_remote_application_name(&mut self) {
        self.remove("remoteapplicationname");
    }

    fn remote_application_program(&self) -> Option<&str> {
        self.get::<&str>("remoteapplicationprogram")
    }

    fn set_remote_application_program(&mut self, value: impl Into<String>) {
        self.insert("remoteapplicationprogram", value.into());
    }

    fn clear_remote_application_program(&mut self) {
        self.remove("remoteapplicationprogram");
    }

    fn server_port(&self) -> Result<Option<u16>, InvalidServerPort> {
        self.get::<i64>("server port")
            .map(|p| u16::try_from(p).ok().filter(|&p| p != 0).ok_or(InvalidServerPort))
            .transpose()
    }

    fn set_server_port(&mut self, value: u16) {
        self.insert("server port", value);
    }

    fn clear_server_port(&mut self) {
        self.remove("server port");
    }

    fn shell_working_directory(&self) -> Option<&str> {
        self.get::<&str>("shell working directory")
    }

    fn set_shell_working_directory(&mut self, value: impl Into<String>) {
        self.insert("shell working directory", value.into());
    }

    fn clear_shell_working_directory(&mut self) {
        self.remove("shell working directory");
    }

    fn usb_devices_to_redirect(&self) -> Option<&str> {
        self.get::<&str>("usbdevicestoredirect")
    }

    fn set_usb_devices_to_redirect(&mut self, value: impl Into<String>) {
        self.insert("usbdevicestoredirect", value.into());
    }

    fn clear_usb_devices_to_redirect(&mut self) {
        self.remove("usbdevicestoredirect");
    }

    fn username(&self) -> Option<&str> {
        self.get::<&str>("username")
    }

    fn set_username(&mut self, value: impl Into<String>) {
        self.insert("username", value.into());
    }

    fn clear_username(&mut self) {
        self.remove("username");
    }

    fn wslg_shared_memory_path(&self) -> Option<&str> {
        self.get::<&str>("wslgsharedmemorypath")
    }

    fn set_wslg_shared_memory_path(&mut self, value: impl Into<String>) {
        self.insert("wslgsharedmemorypath", value.into());
    }

    fn clear_wslg_shared_memory_path(&mut self) {
        self.remove("wslgsharedmemorypath");
    }

    // ── IronRDP extensions ────────────────────────────────────────────────────

    fn autologon(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_autologon")
    }

    fn set_autologon(&mut self, enabled: bool) {
        self.insert("ironrdp_autologon", enabled);
    }

    fn clear_autologon(&mut self) {
        self.remove("ironrdp_autologon");
    }

    fn color_depth(&self) -> Option<u32> {
        self.get::<u32>("ironrdp_colordepth")
    }

    fn set_color_depth(&mut self, depth: u32) {
        self.insert("ironrdp_colordepth", i64::from(depth));
    }

    fn clear_color_depth(&mut self) {
        self.remove("ironrdp_colordepth");
    }

    fn compression_level(&self) -> Option<u32> {
        self.get::<u32>("ironrdp_compressionlevel")
    }

    fn set_compression_level(&mut self, level: u32) {
        self.insert("ironrdp_compressionlevel", i64::from(level));
    }

    fn clear_compression_level(&mut self) {
        self.remove("ironrdp_compressionlevel");
    }

    fn dvc_pipe_proxies(&self) -> impl Iterator<Item = Result<DvcPipeProxy, DvcPipeSpecMissingDelimiter>> {
        self.get::<&str>("ironrdp_dvcpipeproxy")
            .into_iter()
            .flat_map(|value| value.split(','))
            .filter_map(|mut mapping| {
                mapping = mapping.trim();

                if mapping.is_empty() {
                    return None;
                }

                match mapping.split_once('=') {
                    Some((channel, pipe)) => Some(Ok(DvcPipeProxy {
                        channel_name: channel.to_owned(),
                        pipe_name: pipe.to_owned(),
                    })),
                    None => Some(Err(DvcPipeSpecMissingDelimiter)),
                }
            })
    }

    fn set_dvc_pipe_proxies<T>(&mut self, specs: T)
    where
        T: IntoIterator<Item = DvcPipeProxy>,
    {
        let mut value = String::new();

        for spec in specs {
            if !value.is_empty() {
                value.push(',');
            }

            value.push_str(&spec.channel_name);
            value.push('=');
            value.push_str(&spec.pipe_name);
        }

        self.insert("ironrdp_dvcpipeproxy", value);
    }

    fn clear_dvc_pipe_proxies(&mut self) {
        self.remove("ironrdp_dvcpipeproxy");
    }

    fn dvc_plugins(&self) -> impl Iterator<Item = PathBuf> {
        self.get::<&str>("ironrdp_dvcplugin")
            .into_iter()
            .flat_map(|value| value.split(','))
            .map(PathBuf::from)
    }

    fn set_dvc_plugins<'a, T>(&mut self, paths: T)
    where
        T: IntoIterator<Item = &'a std::path::Path>,
    {
        let mut value = String::new();

        for path in paths.into_iter().flat_map(|path| path.to_str()) {
            if !value.is_empty() {
                value.push(',');
            }

            value.push_str(path);
        }

        self.insert("ironrdp_dvcplugin", value);
    }

    fn clear_dvc_plugins(&mut self) {
        self.remove("ironrdp_dvcplugin");
    }

    fn optional_addins(&self) -> impl Iterator<Item = &str> {
        self.get::<&str>("ironrdp_optionaladdin")
            .into_iter()
            .flat_map(|value| value.split(','))
            .filter(|name| !name.is_empty())
    }

    fn set_optional_addins<'a, T>(&mut self, names: T)
    where
        T: IntoIterator<Item = &'a str>,
    {
        let value = names.into_iter().collect::<Vec<_>>().join(",");
        self.insert("ironrdp_optionaladdin", value);
    }

    fn clear_optional_addins(&mut self) {
        self.remove("ironrdp_optionaladdin");
    }

    fn local_ime(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_localime")
    }

    fn set_local_ime(&mut self, enabled: bool) {
        self.insert("ironrdp_localime", enabled);
    }

    fn clear_local_ime(&mut self) {
        self.remove("ironrdp_localime");
    }

    fn enable_qoi(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_qoi")
    }

    fn set_enable_qoi(&mut self, enabled: bool) {
        self.insert("ironrdp_qoi", enabled);
    }

    fn clear_enable_qoi(&mut self) {
        self.remove("ironrdp_qoi");
    }

    fn enable_qoiz(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_qoiz")
    }

    fn set_enable_qoiz(&mut self, enabled: bool) {
        self.insert("ironrdp_qoiz", enabled);
    }

    fn clear_enable_qoiz(&mut self) {
        self.remove("ironrdp_qoiz");
    }

    fn enable_rdpdr(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_rdpdr")
    }

    fn set_enable_rdpdr(&mut self, enabled: bool) {
        self.insert("ironrdp_rdpdr", enabled);
    }

    fn clear_enable_rdpdr(&mut self) {
        self.remove("ironrdp_rdpdr");
    }

    fn enable_smartcard(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_smartcard")
    }

    fn set_enable_smartcard(&mut self, enabled: bool) {
        self.insert("ironrdp_smartcard", enabled);
    }

    fn clear_enable_smartcard(&mut self) {
        self.remove("ironrdp_smartcard");
    }

    fn enable_tls(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_tls")
    }

    fn set_enable_tls(&mut self, enabled: bool) {
        self.insert("ironrdp_tls", enabled);
    }

    fn clear_enable_tls(&mut self) {
        self.remove("ironrdp_tls");
    }

    fn fake_events_interval(&self) -> Option<u32> {
        self.get::<u32>("ironrdp_fakeeventsinterval")
    }

    fn set_fake_events_interval(&mut self, minutes: u32) {
        self.insert("ironrdp_fakeeventsinterval", i64::from(minutes));
    }

    fn clear_fake_events_interval(&mut self) {
        self.remove("ironrdp_fakeeventsinterval");
    }

    fn rdcleanpath_token(&self) -> Option<&str> {
        self.get::<&str>("ironrdp_rdcleanpathtoken")
    }

    fn set_rdcleanpath_token(&mut self, value: impl Into<String>) {
        self.insert("ironrdp_rdcleanpathtoken", value.into());
    }

    fn clear_rdcleanpath_token(&mut self) {
        self.remove("ironrdp_rdcleanpathtoken");
    }

    fn rdcleanpath_url(&self) -> Option<&str> {
        self.get::<&str>("ironrdp_rdcleanpathurl")
    }

    fn set_rdcleanpath_url(&mut self, value: impl Into<String>) {
        self.insert("ironrdp_rdcleanpathurl", value.into());
    }

    fn clear_rdcleanpath_url(&mut self) {
        self.remove("ironrdp_rdcleanpathurl");
    }

    /// Windows named-pipe path for RDP (e.g. Windows Sandbox `\\.\pipe\{VMId}`).
    ///
    /// When set, the client opens this pipe instead of a TCP socket. Pair with
    /// `ironrdp_tls:i:0` and `enablecredsspsupport:i:0` for the Sandbox NamedPipe path.
    fn named_pipe(&self) -> Option<&str> {
        self.get::<&str>("ironrdp_named_pipe")
    }

    fn set_named_pipe(&mut self, value: impl Into<String>) {
        self.insert("ironrdp_named_pipe", value.into());
    }

    fn clear_named_pipe(&mut self) {
        self.remove("ironrdp_named_pipe");
    }

    fn vmconnect_basic(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_vmconnect_basic")
    }

    fn set_vmconnect_basic(&mut self, enabled: bool) {
        self.insert("ironrdp_vmconnect_basic", enabled);
    }

    fn clear_vmconnect_basic(&mut self) {
        self.remove("ironrdp_vmconnect_basic");
    }

    fn vmconnect_current_user(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_vmconnect_current_user")
    }

    fn set_vmconnect_current_user(&mut self, enabled: bool) {
        self.insert("ironrdp_vmconnect_current_user", enabled);
    }

    fn clear_vmconnect_current_user(&mut self) {
        self.remove("ironrdp_vmconnect_current_user");
    }

    fn vmconnect_id(&self) -> Option<&str> {
        self.get::<&str>("ironrdp_vmconnect")
    }

    fn set_vmconnect_id(&mut self, value: impl Into<String>) {
        self.insert("ironrdp_vmconnect", value.into());
    }

    fn clear_vmconnect_id(&mut self) {
        self.remove("ironrdp_vmconnect");
    }

    /// Optional Windows Sandbox id used by agent tooling to resolve RDP config via gRPC.
    fn sandbox_id(&self) -> Option<&str> {
        self.get::<&str>("ironrdp_sandbox_id")
    }

    fn set_sandbox_id(&mut self, value: impl Into<String>) {
        self.insert("ironrdp_sandbox_id", value.into());
    }

    fn clear_sandbox_id(&mut self) {
        self.remove("ironrdp_sandbox_id");
    }

    fn server_pointer(&self) -> Option<bool> {
        self.get::<bool>("ironrdp_serverpointer")
    }

    fn set_server_pointer(&mut self, enabled: bool) {
        self.insert("ironrdp_serverpointer", enabled);
    }

    fn clear_server_pointer(&mut self) {
        self.remove("ironrdp_serverpointer");
    }

    fn dump_bitmap_updates(&self) -> Option<bool> {
        self.get::<bool>("dumpbitmapupdates")
            .or_else(|| self.get::<bool>("DumpBitmapUpdates"))
            .or_else(|| {
                self.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("dumpbitmapupdates"))
                    .and_then(|(_, val)| val.as_int().map(|v| v != 0))
            })
    }

    fn set_dump_bitmap_updates(&mut self, enabled: bool) {
        self.clear_dump_bitmap_updates();
        self.insert("dumpbitmapupdates", enabled);
    }

    fn clear_dump_bitmap_updates(&mut self) {
        let keys: Vec<_> = self
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("dumpbitmapupdates"))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.remove(&key);
        }
    }

    fn recording_path(&self) -> Option<&str> {
        self.get::<&str>("recordingpath")
            .or_else(|| self.get::<&str>("RecordingPath"))
            .or_else(|| {
                self.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("recordingpath"))
                    .and_then(|(_, val)| val.as_str())
            })
    }

    fn set_recording_path(&mut self, value: impl Into<String>) {
        self.clear_recording_path();
        self.insert("recordingpath", value.into());
    }

    fn clear_recording_path(&mut self) {
        let keys: Vec<_> = self
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("recordingpath"))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.remove(&key);
        }
    }

    fn recording_session_id(&self) -> Option<&str> {
        self.get::<&str>("recordingsessionid")
            .or_else(|| self.get::<&str>("RecordingSessionId"))
            .or_else(|| {
                self.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("recordingsessionid"))
                    .and_then(|(_, val)| val.as_str())
            })
    }

    fn set_recording_session_id(&mut self, value: impl Into<String>) {
        self.clear_recording_session_id();
        self.insert("recordingsessionid", value.into());
    }

    fn clear_recording_session_id(&mut self) {
        let keys: Vec<_> = self
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("recordingsessionid"))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.remove(&key);
        }
    }

    // ── Multi-key helpers ─────────────────────────────────────────────────────

    fn clear_gateway(&mut self) {
        self.remove("gatewayhostname");
        self.remove("gatewayusagemethod");
        self.remove("gatewayusername");
        self.remove("gatewaypassword");
        self.remove("GatewayPassword");
    }

    fn drive_redirection(&self) -> Option<DriveRedirection> {
        let drives_to_redirect = self.drives_to_redirect();
        let redirect_drives = self.redirect_drives();
        match (drives_to_redirect.map(str::trim), redirect_drives) {
            (_, Some(false)) => Some(DriveRedirection::default()),
            (Some(value), _) if !value.is_empty() => Some(DriveRedirection::parse(value)),
            (_, Some(true)) => Some(DriveRedirection::all()),
            (None, None) => None,
            _ => Some(DriveRedirection::default()),
        }
    }

    fn set_drive_redirection(&mut self, value: DriveRedirection) {
        self.set_drives_to_redirect(value.to_string());
        self.set_redirect_drives(!value.is_empty());
    }

    fn clear_rdcleanpath(&mut self) {
        self.remove("ironrdp_rdcleanpathurl");
        self.remove("ironrdp_rdcleanpathtoken");
    }
}
