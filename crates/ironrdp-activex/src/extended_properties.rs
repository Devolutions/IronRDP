//! The mstscax `IMsRdpExtendedSettings` property names, as part of the `control` module.
//!
//! mstscax accepts a fixed set of names in `put_Property` and `get_Property`. The names IronRDP can honor are
//! handled here; the others fail with `E_NOTIMPL`, so a host never believes a setting took effect when it did not.

use ironrdp_client::config::RemoteGuardMode;

use super::*;

/// Every name mstscax accepts in `IMsRdpExtendedSettings::put_Property`.
pub(super) const MSTSCAX_PUT_PROPERTY_NAMES: &[&str] = &[
    "AudioPlaybackDevice",
    "AudioCaptureDevice",
    "RequestSessionId",
    "EnableMediaOptimizations",
    "IgnoreServerGeneratedMouseMoves",
    "IgnoreClientSideMouseInput",
    "ConnectionBarShowQualityButton",
    "RDGIsKDCProxy",
    "KDCProxyName",
    "ShowSessionDiagnostics",
    "ConnectToChildSession",
    "ConnectToAgentSession",
    "PhysicalDesktopWidth",
    "PhysicalDesktopHeight",
    "DesktopOrientation",
    "DesktopScaleFactor",
    "DeviceScaleFactor",
    "DisableCredentialsDelegation",
    "EnableFrameBufferRedirection",
    "FrameBufferRedirectionPresenter",
    "EnableRemoteEdgeBar",
    "RdpPerfLogger",
    "DisableFullScreenHotkey",
    "EnableRemoteTouchVisuals",
    "DisableTouchRemoting",
    "DisableTouchpadAppGestureRemoting",
    "DisableTouchpadGlobalGestureRemoting",
    "MaximumTouchContacts",
    "ZoomLevel",
    "TouchDevicePresent",
    "DisableSeamlessLanguageBar",
    "ShowConnectionInformation",
    "HvSocketServiceId",
    "HvSocketEnabled",
    "WslgModeEnabled",
    "WslgSharedMemoryPath",
    "AppContainerID",
    "DisplayViewOrientation",
    "MonitorGapWidth",
    "CounterRotateTopLandscapeDisplay",
    "IgnoreCursors",
    "RdpAllowTestRecording",
    "RdpSetRecorderDLLName",
    "DisableAutoReconnectComponent",
    "IsCollabScenario",
    "EnableZoom",
    "EnableHardwareMode",
    "RequestUseNewOutputPresenter",
    "DisableH264HardwareDecode",
    "CorrelationId",
    "DiagnosticsInfo",
    "RDmiDiagnosticsUrl",
    "EndpointFedAuth",
    "EnableRdsAadAuth",
    "allowed security protocols",
    "HvsiPolicy",
    "RestrictedLogon",
    "RedirectedAuthentication",
    "UseURCP",
    "HiDefRemoteAppContainerGUID",
    "GatewayCertificateLogonAuthority",
    "MultipenRemotingSupported",
    "AllowSasSequenceTransmission",
    "EnableLocationRedirection",
    "SelectedMonitors",
    "Workspace Id",
    "PrintingProgressMode",
    "ClientDeviceName",
    "SuspendHeartbeatCheck",
    "ManualClipboardSyncEnabled",
    "EnableVailMonitorConfig",
    "UiaCrossMachineServices",
    "UiaRemoteMachineId",
    "AllowAxToContainerEvents",
    "AllowRelativeMouseMode",
    "RedirectTextProcessing",
    "RemoteAppMouseMoveInject",
    "RedirectionWarningDialogVersion",
    "RemoteApplicationAppID",
    "RemoteApplicationFile",
];

/// The names mstscax accepts only in `IMsRdpExtendedSettings::get_Property`.
pub(super) const MSTSCAX_GET_ONLY_PROPERTY_NAMES: &[&str] = &[
    "RailMode",
    "RemoteSessionId",
    "ServerSupportsEdgeActions",
    "ServerSupportsEdgeActions2",
    "TSGTransportIsUsed",
    "UDPTransportConnected",
];

const ALLOWED_PROTOCOL_TLS: u32 = 0x01;
const ALLOWED_PROTOCOL_CREDSSP: u32 = 0x0A;
const ALLOWED_PROTOCOL_RDSTLS: u32 = 0x04;
const ALLOWED_PROTOCOL_RDS_AAD: u32 = 0x10;

/// Parsed `IMsRdpExtendedSettings["allowed security protocols"]` policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AllowedSecurityProtocols {
    pub(super) raw: String,
    pub(super) mask: u32,
}

fn parse_allowed_security_protocols(value: &str) -> Result<AllowedSecurityProtocols> {
    if 256 < value.encode_utf16().count() {
        return Err(Error::new(
            E_INVALIDARG,
            "allowed security protocols exceeds 256 UTF-16 code units",
        ));
    }
    let mask = if value == "*" {
        u32::MAX
    } else {
        let mut mask = 0u32;
        for token in value.split(';').filter(|token| !token.is_empty()) {
            if token.eq_ignore_ascii_case("TLS") {
                mask |= ALLOWED_PROTOCOL_TLS;
            } else if token.eq_ignore_ascii_case("CredSSP") {
                mask |= ALLOWED_PROTOCOL_CREDSSP;
            } else if token.eq_ignore_ascii_case("RDSTLS") {
                mask |= ALLOWED_PROTOCOL_RDSTLS;
            } else if token.eq_ignore_ascii_case("RDS AAD Auth") {
                mask |= ALLOWED_PROTOCOL_RDS_AAD;
            }
        }
        mask
    };
    Ok(AllowedSecurityProtocols {
        raw: value.to_owned(),
        mask,
    })
}

/// Settings from mstscax extended property names that have no AdvancedSettings counterpart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExtendedSettings {
    /// `PhysicalDesktopWidth` in millimeters; zero leaves the physical size unspecified.
    pub(super) physical_desktop_width: u32,
    /// `PhysicalDesktopHeight` in millimeters; zero leaves the physical size unspecified.
    pub(super) physical_desktop_height: u32,
    /// `DesktopOrientation`; `None` derives landscape or portrait from the desktop size.
    pub(super) desktop_orientation: Option<ironrdp_pdu::gcc::MonitorOrientation>,
    /// `DeviceScaleFactor`; `None` follows the desktop scale factor.
    pub(super) device_scale_factor: Option<DeviceScaleFactor>,
    /// `SelectedMonitors`: indices into the local monitor enumeration. Empty selects every monitor.
    pub(super) selected_monitors: Vec<u32>,
    /// `EnableLocationRedirection`.
    pub(super) enable_location_redirection: bool,
    /// `DisableAutoReconnectComponent`.
    pub(super) disable_auto_reconnect: bool,
    /// `DisableTouchRemoting`: touch input falls back to mouse emulation.
    pub(super) disable_touch_remoting: bool,
    /// `MaximumTouchContacts`, advertised over RDPEI.
    pub(super) max_touch_contacts: u16,
    /// `AudioPlaybackDevice`: a WASAPI endpoint ID; empty follows the system default.
    pub(super) audio_playback_device: String,
    /// `AudioCaptureDevice`: a WASAPI endpoint ID; empty follows the system default.
    pub(super) audio_capture_device: String,
    pub(super) restricted_logon: bool,
    pub(super) remote_guard_mode: RemoteGuardMode,
    pub(super) disable_credentials_delegation: bool,
    pub(super) rdg_is_kdc_proxy: bool,
    pub(super) kdc_proxy_name: String,
    pub(super) kdc_proxy_url: String,
    pub(super) server_identity: String,
    pub(super) mouse_jiggler: bool,
    pub(super) jiggler_seconds: u32,
    pub(super) jiggler_method: u32,
    pub(super) enable_rds_aad_auth: bool,
    pub(super) ignore_cursors: bool,
    pub(super) host_pool_id: String,
    pub(super) arm_path: String,
    pub(super) workspace_id: String,
    pub(super) aad_tenant_id: String,
    pub(super) wvd_endpoint_pool: String,
    pub(super) rdmi_resource_provider: String,
    pub(super) rdmi_diagnostics_url: String,
    pub(super) rdmi_eh_discovery_url: String,
    pub(super) disable_h264_hardware_decode: bool,
    pub(super) enable_media_optimizations: bool,
    pub(super) hv_socket_enabled: bool,
    pub(super) hv_socket_service_id: String,
    pub(super) redirect_text_processing: bool,
    pub(super) redirect_multiple_audio_devices: bool,
    pub(super) sync_server_default_audio_device: bool,
    pub(super) enable_core_input: bool,
    pub(super) endpoint_fed_auth: bool,
    pub(super) gateway_certificate_logon_authority: String,
    pub(super) use_urcp: bool,
    pub(super) suspend_heartbeat_check: bool,
    pub(super) connection_bar_show_quality_button: bool,
    pub(super) show_session_diagnostics: bool,
    pub(super) request_use_new_output_presenter: bool,
    pub(super) wslg_mode_enabled: bool,
    pub(super) wslg_shared_memory_path: String,
    pub(super) app_container_id: String,
    pub(super) enable_vail_monitor_config: bool,
    pub(super) uia_cross_machine_services: bool,
    pub(super) uia_remote_machine_id: String,
    pub(super) remote_application_app_id: String,
    pub(super) remote_application_file: String,
    pub(super) enable_zoom: bool,
    pub(super) disable_touchpad_app_gesture_remoting: bool,
    pub(super) disable_touchpad_global_gesture_remoting: bool,
    pub(super) printing_progress_mode: u32,
    pub(super) hidef_remote_app_container_guid: String,
    pub(super) multipen_remoting_supported: bool,
    pub(super) remote_app_mouse_move_inject: bool,
    pub(super) redirection_warning_dialog_version: u32,
    pub(super) allowed_security_protocols: Option<AllowedSecurityProtocols>,
}

impl Default for ExtendedSettings {
    fn default() -> Self {
        Self {
            physical_desktop_width: 0,
            physical_desktop_height: 0,
            desktop_orientation: None,
            device_scale_factor: None,
            selected_monitors: Vec::new(),
            enable_location_redirection: true,
            disable_auto_reconnect: false,
            disable_touch_remoting: false,
            max_touch_contacts: ironrdp_client::rdp::RDPEI_MAX_TOUCH_CONTACTS,
            audio_playback_device: String::new(),
            audio_capture_device: String::new(),
            restricted_logon: false,
            remote_guard_mode: RemoteGuardMode::Disabled,
            disable_credentials_delegation: false,
            rdg_is_kdc_proxy: false,
            kdc_proxy_name: String::new(),
            kdc_proxy_url: String::new(),
            server_identity: String::new(),
            mouse_jiggler: false,
            jiggler_seconds: 60,
            jiggler_method: 0,
            enable_rds_aad_auth: false,
            ignore_cursors: false,
            host_pool_id: String::new(),
            arm_path: String::new(),
            workspace_id: String::new(),
            aad_tenant_id: String::new(),
            wvd_endpoint_pool: String::new(),
            rdmi_resource_provider: String::new(),
            rdmi_diagnostics_url: String::new(),
            rdmi_eh_discovery_url: String::new(),
            disable_h264_hardware_decode: false,
            enable_media_optimizations: false,
            hv_socket_enabled: false,
            hv_socket_service_id: String::new(),
            redirect_text_processing: false,
            redirect_multiple_audio_devices: false,
            sync_server_default_audio_device: false,
            enable_core_input: false,
            endpoint_fed_auth: false,
            gateway_certificate_logon_authority: String::new(),
            use_urcp: false,
            suspend_heartbeat_check: false,
            connection_bar_show_quality_button: false,
            show_session_diagnostics: false,
            request_use_new_output_presenter: false,
            wslg_mode_enabled: false,
            wslg_shared_memory_path: String::new(),
            app_container_id: String::new(),
            enable_vail_monitor_config: false,
            uia_cross_machine_services: false,
            uia_remote_machine_id: String::new(),
            remote_application_app_id: String::new(),
            remote_application_file: String::new(),
            enable_zoom: false,
            disable_touchpad_app_gesture_remoting: false,
            disable_touchpad_global_gesture_remoting: false,
            printing_progress_mode: 0,
            hidef_remote_app_container_guid: String::new(),
            multipen_remoting_supported: false,
            remote_app_mouse_move_inject: false,
            redirection_warning_dialog_version: 0,
            allowed_security_protocols: None,
        }
    }
}

impl ExtendedSettings {
    pub(super) fn apply_authentication(
        &self,
        builder: ConfigBuilder,
        kerberos_config: Option<ironrdp_connector::credssp::KerberosConfig>,
        client_name: &str,
        gateway_endpoint: Option<&str>,
        allow_delegation_disabled: bool,
    ) -> Result<ConfigBuilder> {
        use ironrdp_connector::credssp::{KdcResolution, KerberosConfig};

        if self.disable_credentials_delegation
            && !self.restricted_logon
            && !self.remote_guard_mode.is_enabled()
            && !allow_delegation_disabled
        {
            return Err(Error::new(
                E_INVALIDARG,
                "DisableCredentialsDelegation requires RestrictedLogon or RedirectedAuthentication",
            ));
        }
        let proxy_url = if !self.kdc_proxy_url.is_empty() {
            Some(validate_kdc_proxy_url(&self.kdc_proxy_url)?)
        } else if !self.kdc_proxy_name.is_empty() {
            Some(kdc_proxy_name_url(&self.kdc_proxy_name)?)
        } else if self.rdg_is_kdc_proxy {
            let endpoint = gateway_endpoint
                .ok_or_else(|| Error::new(E_INVALIDARG, "RDGIsKDCProxy requires an active RD Gateway transport"))?;
            Some(kdc_proxy_name_url(endpoint)?)
        } else {
            None
        };
        let kerberos_config = match (kerberos_config, proxy_url) {
            (Some(mut config), Some(url)) => {
                config.kdc_resolution = KdcResolution::KdcUrl(Some(url));
                Some(config)
            }
            (None, Some(url)) => Some(KerberosConfig {
                kdc_resolution: KdcResolution::KdcUrl(Some(url)),
                hostname: client_name.to_owned(),
            }),
            (config, None) => config,
        };
        let builder = builder
            .with_restricted_admin(self.restricted_logon)
            .with_remote_guard_mode(self.remote_guard_mode);
        Ok(if let Some(config) = kerberos_config {
            builder.with_kerberos_config(config)
        } else {
            builder
        })
    }

    /// The physical desktop size, when both dimensions are specified.
    pub(super) fn physical_desktop_size(&self) -> Option<(u32, u32)> {
        (self.physical_desktop_width != 0 && self.physical_desktop_height != 0)
            .then_some((self.physical_desktop_width, self.physical_desktop_height))
    }

    /// Applies `allowed security protocols` on top of the explicit `enable_credssp`/`enable_tls` flags.
    pub(super) fn resolve_security_protocols(
        &self,
        enable_credssp: Option<bool>,
        enable_tls: Option<bool>,
    ) -> Result<(Option<bool>, Option<bool>)> {
        let Some(allowed) = &self.allowed_security_protocols else {
            return Ok((enable_credssp, enable_tls));
        };
        if allowed.mask == u32::MAX {
            return Ok((enable_credssp, enable_tls));
        }
        let allow_tls = (allowed.mask & ALLOWED_PROTOCOL_TLS) != 0;
        let allow_credssp = (allowed.mask & ALLOWED_PROTOCOL_CREDSSP) != 0;
        if !allow_tls && !allow_credssp {
            return Err(Error::new(
                E_NOTIMPL,
                "allowed security protocols excludes TLS and CredSSP",
            ));
        }
        let credssp = if !allow_credssp {
            Some(false)
        } else if !allow_tls {
            Some(true)
        } else {
            enable_credssp
        };
        Ok((credssp, Some(allow_tls)))
    }
}

fn validate_kdc_proxy_url(value: &str) -> Result<url::Url> {
    let url = url::Url::parse(value).map_err(|_| Error::new(E_INVALIDARG, "invalid KDC proxy URL"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(Error::new(
            E_INVALIDARG,
            "KDC proxy URL must use HTTPS without credentials, a query or a fragment",
        ));
    }
    Ok(url)
}

fn kdc_proxy_name_url(value: &str) -> Result<url::Url> {
    if value.is_empty() || value.contains(['\\', '@', '?', '#']) {
        return Err(Error::new(
            E_INVALIDARG,
            "KDC proxy name must be a hostname with an optional port",
        ));
    }
    // MsRdpEx accepts `host:port:path` in addition to `host[:port]` (dll/RdpSettings.cpp).
    if !value.starts_with('[') {
        let mut parts = value.splitn(3, ':');
        if let (Some(host), Some(port), Some(path)) = (parts.next(), parts.next(), parts.next())
            && !host.is_empty()
            && port.parse::<u16>().is_ok()
            && !path.is_empty()
        {
            let path = path.trim_start_matches('/');
            return validate_kdc_proxy_url(&format!("https://{host}:{port}/{path}"));
        }
    }
    if value.contains('/') {
        return Err(Error::new(
            E_INVALIDARG,
            "KDC proxy name must be a hostname with an optional port",
        ));
    }
    validate_kdc_proxy_url(&format!("https://{value}/KdcProxy"))
}

/// Converts a WASAPI endpoint ID, as mstscax receives it, into an IronRDP audio device selector.
///
/// MMDevice endpoint IDs start with `{`; anything else is passed through, so an IronRDP device ID or name keeps
/// working.
pub(super) fn audio_device_selector(endpoint: &str) -> Option<String> {
    if endpoint.is_empty() {
        None
    } else if endpoint.starts_with('{') {
        Some(format!("wasapi:{endpoint}"))
    } else {
        Some(endpoint.to_owned())
    }
}

/// Parses a monitor selection: monitor indices separated by commas or semicolons.
pub(super) fn parse_selected_monitors(value: &str) -> Result<Vec<u32>> {
    let mut monitors = Vec::new();
    for entry in value.split([',', ';']).map(str::trim).filter(|entry| !entry.is_empty()) {
        let monitor = entry
            .parse::<u32>()
            .map_err(|_| Error::new(E_INVALIDARG, "SelectedMonitors must list monitor indices"))?;
        if !monitors.contains(&monitor) {
            monitors.push(monitor);
        }
    }
    Ok(monitors)
}

pub(super) fn format_selected_monitors(monitors: &[u32]) -> String {
    monitors.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// Keeps the monitors `selected` lists, in local enumeration order. An empty selection keeps every monitor.
///
/// When the primary monitor is not selected, the first selected monitor becomes the session's primary monitor.
/// Indices that name no local monitor are ignored, but at least one selected monitor must exist.
pub(super) fn select_host_monitors(host_monitors: Vec<HostMonitor>, selected: &[u32]) -> Result<Vec<HostMonitor>> {
    if selected.is_empty() {
        return Ok(host_monitors);
    }
    let mut monitors = host_monitors
        .into_iter()
        .enumerate()
        .filter_map(|(index, monitor)| {
            let index = u32::try_from(index).ok()?;
            selected.contains(&index).then_some((index, monitor))
        })
        .collect::<Vec<_>>();
    if !monitors.iter().any(|(_, monitor)| monitor.primary) {
        let primary = selected
            .iter()
            .find_map(|selected| monitors.iter().position(|(index, _)| index == selected))
            .ok_or_else(|| Error::new(E_INVALIDARG, "SelectedMonitors names no local monitor"))?;
        monitors[primary].1.primary = true;
    }
    Ok(monitors.into_iter().map(|(_, monitor)| monitor).collect())
}

/// Builds the GCC Client Monitor Extended Data matching the monitors of `topology`.
///
/// `desktop_scale_factor` and `device_scale_factor`, when set, override every monitor's own scale, as in
/// [`MonitorTopology::display_control_layout`]. The physical size is left unspecified.
pub(super) fn client_monitor_extended_data(
    topology: &MonitorTopology,
    desktop_scale_factor: Option<u32>,
    device_scale_factor: Option<DeviceScaleFactor>,
) -> ironrdp_pdu::gcc::ClientMonitorExtendedData {
    use ironrdp_pdu::gcc::{ClientMonitorExtendedData, ExtendedMonitorInfo};

    ClientMonitorExtendedData {
        extended_monitors_info: topology
            .attributes
            .iter()
            .map(|attributes| {
                let desktop_scale_factor = MonitorLayoutEntry::adjust_desktop_scale_factor(
                    desktop_scale_factor.unwrap_or(attributes.desktop_scale_factor),
                );
                ExtendedMonitorInfo {
                    physical_width: 0,
                    physical_height: 0,
                    orientation: gcc_orientation(attributes.orientation),
                    desktop_scale_factor,
                    device_scale_factor: device_scale_factor
                        .unwrap_or_else(|| DeviceScaleFactor::from_desktop_scale_factor(desktop_scale_factor))
                        .value(),
                }
            })
            .collect(),
    }
}

fn gcc_orientation(orientation: MonitorOrientation) -> ironrdp_pdu::gcc::MonitorOrientation {
    match orientation {
        MonitorOrientation::Landscape => ironrdp_pdu::gcc::MonitorOrientation::Landscape,
        MonitorOrientation::Portrait => ironrdp_pdu::gcc::MonitorOrientation::Portrait,
        MonitorOrientation::LandscapeFlipped => ironrdp_pdu::gcc::MonitorOrientation::LandscapeFlipped,
        MonitorOrientation::PortraitFlipped => ironrdp_pdu::gcc::MonitorOrientation::PortraitFlipped,
    }
}

fn gcc_orientation_from_angle(angle: u32) -> Option<ironrdp_pdu::gcc::MonitorOrientation> {
    MonitorOrientation::from_angle(angle).map(gcc_orientation)
}

/// Reads an mstscax `VT_UI4` property value. `VT_I4` is accepted too, as scripting hosts pass integers that way.
fn variant_u32(value: &VARIANT) -> Result<u32> {
    let header = variant_header(value);
    match header.vt {
        VT_UI4 => Ok(unsafe { header.Anonymous.ulVal }),
        VT_I4 => u32::try_from(unsafe { header.Anonymous.lVal })
            .map_err(|_| Error::new(E_INVALIDARG, "the property value must not be negative")),
        _ => Err(Error::from_hresult(DISP_E_TYPEMISMATCH)),
    }
}

fn variant_u32_out(value: u32) -> VARIANT {
    let mut variant = VARIANT::default();
    let header = variant_header_mut(&mut variant);
    header.vt = VT_UI4;
    header.Anonymous.ulVal = value;
    variant
}

const MSRDPEX_NAMES: &[&str] = &[
    "KDCProxyURL",
    "UserSpecifiedServerName",
    "EnableMouseJiggler",
    "MouseJigglerInterval",
    "MouseJigglerMethod",
    "AllowBackgroundInput",
    "NegotiateSecurityLayer",
    "ClearTextPassword",
    "GatewayPassword",
    "HostPoolId",
    "armPath",
    "AADTenantId",
    "WvdEndpointPool",
    "RDmiResourceProvider",
    "RDmiEHDiscoveryUrl",
    "RedirectMultipleAudioDevices",
    "SyncServerDefaultAudioDevice",
    "EnableCoreInput",
];

fn validate_server_identity(name: &str) -> Result<()> {
    if name.is_empty() || name.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    if name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        Ok(())
    } else {
        Err(Error::from_hresult(E_INVALIDARG))
    }
}

/// Handles the mstscax extended property `name` when IronRDP supports it, or returns `None`.
pub(super) fn put_property(control: &Control, name: &str, value: *mut VARIANT) -> Option<Result<()>> {
    let name = MSTSCAX_PUT_PROPERTY_NAMES
        .iter()
        .copied()
        .chain(MSRDPEX_NAMES.iter().copied())
        .find(|candidate| candidate.eq_ignore_ascii_case(name))?;
    // An unsupported name returns `None` before the value is examined, so the caller reports `E_NOTIMPL` even for a
    // null value.
    let apply = supported_property_put(name)?;
    if value.is_null() {
        return Some(Err(Error::from_hresult(E_POINTER)));
    }
    let value = unsafe { &*value };
    trace_host_call(&format!("IMsRdpExtendedSettings::put_{name}"));
    Some(apply(control, value))
}

type PropertyPut = fn(&Control, &VARIANT) -> Result<()>;

/// Returns how to apply the extended property `name`, or `None` when IronRDP does not support it.
fn supported_property_put(name: &str) -> Option<PropertyPut> {
    let apply: PropertyPut = match name {
        "UserSpecifiedServerName" => |control, value| {
            before_connecting(control, |settings| {
                let name = variant_string(value, ptr::null_mut())?;
                validate_server_identity(&name)?;
                settings.extended.server_identity = name;
                Ok(())
            })
        },
        "ClearTextPassword" => |control, value| {
            before_connecting(control, |_| {
                control.settings.borrow_mut().password = Some(variant_string(value, ptr::null_mut())?);
                Ok(())
            })
        },
        "GatewayPassword" => |control, value| {
            before_connecting(control, |settings| {
                settings.gateway_password = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "AllowBackgroundInput" => |control, value| {
            control.compatibility.borrow_mut().allow_background_input =
                i32::from(variant_bool(value, ptr::null_mut())?);
            Ok(())
        },
        "NegotiateSecurityLayer" => |control, value| {
            before_connecting(control, |settings| {
                settings
                    .vmconnect
                    .set_negotiate_security_layer(variant_bool(value, ptr::null_mut())?);
                Ok(())
            })
        },
        "EnableMouseJiggler" => |control, value| {
            before_connecting(control, |settings| {
                settings.extended.mouse_jiggler = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "MouseJigglerInterval" => |control, value| {
            before_connecting(control, |settings| {
                let seconds = variant_u32(value)?;
                if !(1..=i32::MAX as u32 / 1000).contains(&seconds) {
                    return Err(Error::from_hresult(E_INVALIDARG));
                }
                settings.extended.jiggler_seconds = seconds;
                Ok(())
            })
        },
        "MouseJigglerMethod" => |control, value| {
            before_connecting(control, |settings| {
                let method = variant_u32(value)?;
                if !matches!(method, 0 | 1) {
                    return Err(Error::from_hresult(E_INVALIDARG));
                }
                settings.extended.jiggler_method = method;
                Ok(())
            })
        },
        "EnableFrameBufferRedirection" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.vmconnect.framebuffer_redirection = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        // Settings the session reads at any time.
        "DisableTouchRemoting" => |control, value| {
            control.compatibility.borrow_mut().extended.disable_touch_remoting = variant_bool(value, ptr::null_mut())?;
            Ok(())
        },
        "DisableAutoReconnectComponent" => |control, value| {
            control.compatibility.borrow_mut().extended.disable_auto_reconnect = variant_bool(value, ptr::null_mut())?;
            Ok(())
        },
        // A host must not infer that hardware capture is available on the software renderer.
        "EnableHardwareMode" => |_, value| {
            if variant_bool(value, ptr::null_mut()).map_err(|_| Error::from_hresult(E_FAIL))? {
                Err(Error::from_hresult(E_NOTIMPL))
            } else {
                Ok(())
            }
        },
        // IronRDP always sets INFO_LOGONNOTIFY, so the server always reports the session ID.
        "RequestSessionId" => |_, value| {
            if variant_bool(value, ptr::null_mut())? {
                Ok(())
            } else {
                Err(Error::from_hresult(E_NOTIMPL))
            }
        },
        // IronRDP synchronizes the clipboard automatically and has no connection information panel.
        "ManualClipboardSyncEnabled" | "ShowConnectionInformation" => |_, value| {
            if variant_bool(value, ptr::null_mut())? {
                Err(Error::from_hresult(E_NOTIMPL))
            } else {
                Ok(())
            }
        },
        // The remaining settings shape the connection, so they only change before it starts.
        "RestrictedLogon" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.restricted_logon = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RedirectedAuthentication" => |control, value| {
            before_connecting(control, |compatibility| {
                let enabled = variant_bool(value, ptr::null_mut())?;
                compatibility.extended.remote_guard_mode = if enabled {
                    RemoteGuardMode::Negotiate
                } else {
                    RemoteGuardMode::Disabled
                };
                if enabled {
                    compatibility.enable_auto_reconnect = false;
                }
                Ok(())
            })
        },
        "DisableCredentialsDelegation" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.disable_credentials_delegation = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RDGIsKDCProxy" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.rdg_is_kdc_proxy = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "KDCProxyName" => |control, value| {
            before_connecting(control, |compatibility| {
                let name = validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                if !name.is_empty() {
                    kdc_proxy_name_url(&name)?;
                }
                compatibility.extended.kdc_proxy_name = name;
                Ok(())
            })
        },
        "KDCProxyURL" => |control, value| {
            before_connecting(control, |compatibility| {
                let url = validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                if !url.is_empty() {
                    validate_kdc_proxy_url(&url)?;
                }
                compatibility.extended.kdc_proxy_url = url;
                Ok(())
            })
        },
        "AudioPlaybackDevice" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.audio_playback_device =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "AudioCaptureDevice" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.audio_capture_device =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "PhysicalDesktopWidth" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.physical_desktop_width = variant_u32(value)?;
                Ok(())
            })
        },
        "PhysicalDesktopHeight" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.physical_desktop_height = variant_u32(value)?;
                Ok(())
            })
        },
        "DesktopOrientation" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.desktop_orientation = Some(
                    gcc_orientation_from_angle(variant_u32(value)?)
                        .ok_or_else(|| Error::new(E_INVALIDARG, "orientation must be 0, 90, 180 or 270 degrees"))?,
                );
                Ok(())
            })
        },
        "DesktopScaleFactor" => |control, value| {
            before_connecting(control, |compatibility| {
                let scale = variant_u32(value)?;
                if !(100..=500).contains(&scale) {
                    return Err(Error::new(
                        E_INVALIDARG,
                        "desktop scale factor must be between 100 and 500",
                    ));
                }
                compatibility.desktop_scale_factor = Some(scale);
                Ok(())
            })
        },
        "DeviceScaleFactor" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.device_scale_factor = Some(
                    DeviceScaleFactor::from_value(variant_u32(value)?)
                        .ok_or_else(|| Error::new(E_INVALIDARG, "device scale factor must be 100, 140 or 180"))?,
                );
                Ok(())
            })
        },
        "MaximumTouchContacts" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.max_touch_contacts = variant_u32(value)
                    .ok()
                    .filter(|contacts| (1..=256).contains(contacts))
                    .and_then(|contacts| u16::try_from(contacts).ok())
                    .ok_or_else(|| Error::new(E_INVALIDARG, "maximum touch contacts must be between 1 and 256"))?;
                Ok(())
            })
        },
        "EnableLocationRedirection" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.enable_location_redirection = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "SelectedMonitors" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.selected_monitors =
                    parse_selected_monitors(&variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "CorrelationId" => |control, value| {
            before_connecting(control, |_| {
                let raw = variant_string(value, ptr::null_mut())?;
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    control.correlation_id.set(None);
                    return Ok(());
                }
                let inner = trimmed
                    .strip_prefix('{')
                    .and_then(|rest| rest.strip_suffix('}'))
                    .unwrap_or(trimmed);
                let parsed =
                    GUID::try_from(inner).map_err(|_| Error::new(E_INVALIDARG, "correlation id must be a GUID"))?;
                control.correlation_id.set(Some(parsed));
                Ok(())
            })
        },
        "EnableRdsAadAuth" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.enable_rds_aad_auth = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "IgnoreCursors" => |control, value| {
            let ignore = variant_bool(value, ptr::null_mut())?;
            control.compatibility.borrow_mut().extended.ignore_cursors = ignore;
            if ignore {
                control.replace_pointer(crate::cursor::Pointer::Default);
            }
            Ok(())
        },
        "HostPoolId" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.host_pool_id = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "armPath" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.arm_path = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "Workspace Id" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.workspace_id = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "AADTenantId" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.aad_tenant_id = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "WvdEndpointPool" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.wvd_endpoint_pool = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RDmiResourceProvider" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.rdmi_resource_provider = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RDmiDiagnosticsUrl" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.rdmi_diagnostics_url = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RDmiEHDiscoveryUrl" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.rdmi_eh_discovery_url = variant_string(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "DisableH264HardwareDecode" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.disable_h264_hardware_decode = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "EnableMediaOptimizations" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.enable_media_optimizations = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "HvSocketEnabled" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.hv_socket_enabled = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "HvSocketServiceId" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.hv_socket_service_id =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "RedirectTextProcessing" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.redirect_text_processing = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RedirectMultipleAudioDevices" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.redirect_multiple_audio_devices = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "SyncServerDefaultAudioDevice" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.sync_server_default_audio_device = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "EnableCoreInput" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.enable_core_input = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "EndpointFedAuth" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.endpoint_fed_auth = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "GatewayCertificateLogonAuthority" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.gateway_certificate_logon_authority =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "UseURCP" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.use_urcp = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "SuspendHeartbeatCheck" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.suspend_heartbeat_check = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "ConnectionBarShowQualityButton" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.connection_bar_show_quality_button = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "ShowSessionDiagnostics" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.show_session_diagnostics = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RequestUseNewOutputPresenter" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.request_use_new_output_presenter = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "WslgModeEnabled" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.wslg_mode_enabled = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "WslgSharedMemoryPath" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.wslg_shared_memory_path =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "AppContainerID" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.app_container_id =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "EnableVailMonitorConfig" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.enable_vail_monitor_config = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "UiaCrossMachineServices" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.uia_cross_machine_services = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "UiaRemoteMachineId" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.uia_remote_machine_id =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "RemoteApplicationAppID" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.remote_application_app_id =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "RemoteApplicationFile" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.remote_application_file =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "EnableZoom" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.enable_zoom = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "DisableTouchpadAppGestureRemoting" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.disable_touchpad_app_gesture_remoting = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "DisableTouchpadGlobalGestureRemoting" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.disable_touchpad_global_gesture_remoting = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "PrintingProgressMode" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.printing_progress_mode = variant_u32(value)?;
                Ok(())
            })
        },
        "HiDefRemoteAppContainerGUID" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.hidef_remote_app_container_guid =
                    validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                Ok(())
            })
        },
        "MultipenRemotingSupported" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.multipen_remoting_supported = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RemoteAppMouseMoveInject" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.remote_app_mouse_move_inject = variant_bool(value, ptr::null_mut())?;
                Ok(())
            })
        },
        "RedirectionWarningDialogVersion" => |control, value| {
            before_connecting(control, |compatibility| {
                compatibility.extended.redirection_warning_dialog_version = variant_u32(value)?;
                Ok(())
            })
        },
        "allowed security protocols" => |control, value| {
            before_connecting(control, |compatibility| {
                let raw = variant_string(value, ptr::null_mut())?;
                compatibility.extended.allowed_security_protocols = if raw.is_empty() {
                    None
                } else {
                    Some(parse_allowed_security_protocols(&raw)?)
                };
                Ok(())
            })
        },
        _ => return None,
    };
    Some(apply)
}

/// Applies a setting that shapes the connection, which only changes before the connection starts.
fn before_connecting(control: &Control, apply: impl FnOnce(&mut CompatibilitySettings) -> Result<()>) -> Result<()> {
    let mut compatibility = control.compatibility.borrow_mut();
    active_x_connection_settings_mutable(control.state.get(), &compatibility)?;
    apply(&mut compatibility)
}

/// Reads the mstscax extended property `name` when IronRDP supports it, or returns `None`.
pub(super) fn get_property(control: &Control, name: &str, value: *mut VARIANT) -> Option<Result<()>> {
    let name = MSTSCAX_PUT_PROPERTY_NAMES
        .iter()
        .chain(MSTSCAX_GET_ONLY_PROPERTY_NAMES)
        .copied()
        .chain(MSRDPEX_NAMES.iter().copied())
        .find(|candidate| candidate.eq_ignore_ascii_case(name))?;
    let compatibility = control.compatibility.borrow();
    let extended = &compatibility.extended;
    let variant = match name {
        "UserSpecifiedServerName" => variant_bstr(extended.server_identity.clone()),
        "EnableMouseJiggler" => variant_bool_value(extended.mouse_jiggler),
        "MouseJigglerInterval" => variant_i32(extended.jiggler_seconds as i32),
        "MouseJigglerMethod" => variant_i32(extended.jiggler_method as i32),
        "AllowBackgroundInput" => variant_bool_value(compatibility.allow_background_input != 0),
        "NegotiateSecurityLayer" => variant_bool_value(compatibility.vmconnect.negotiate_security_layer()),
        "AudioPlaybackDevice" => variant_bstr(extended.audio_playback_device.clone()),
        "AudioCaptureDevice" => variant_bstr(extended.audio_capture_device.clone()),
        "RestrictedLogon" => variant_bool_value(extended.restricted_logon),
        "RedirectedAuthentication" => variant_bool_value(extended.remote_guard_mode.is_enabled()),
        "DisableCredentialsDelegation" => variant_bool_value(
            extended.disable_credentials_delegation
                || extended.restricted_logon
                || extended.remote_guard_mode.is_enabled(),
        ),
        "RDGIsKDCProxy" => variant_bool_value(extended.rdg_is_kdc_proxy),
        "KDCProxyName" => variant_bstr(extended.kdc_proxy_name.clone()),
        "KDCProxyURL" => variant_bstr(extended.kdc_proxy_url.clone()),
        "RequestSessionId" => variant_bool_value(true),
        "PhysicalDesktopWidth" => variant_u32_out(extended.physical_desktop_width),
        "PhysicalDesktopHeight" => variant_u32_out(extended.physical_desktop_height),
        "DesktopOrientation" => variant_u32_out(u32::from(
            extended
                .desktop_orientation
                .map_or(0, |orientation| orientation.as_u16()),
        )),
        "DesktopScaleFactor" => variant_u32_out(compatibility.desktop_scale_factor.unwrap_or(100)),
        "DeviceScaleFactor" => variant_u32_out(
            extended
                .device_scale_factor
                .map_or(100, |device_scale_factor| device_scale_factor.value()),
        ),
        "DisableTouchRemoting" => variant_bool_value(extended.disable_touch_remoting),
        "MaximumTouchContacts" => variant_u32_out(u32::from(extended.max_touch_contacts)),
        "ShowConnectionInformation" | "ManualClipboardSyncEnabled" => variant_bool_value(false),
        // Like mstscax, the value cannot be read back.
        "EnableHardwareMode" => return Some(Err(Error::from_hresult(E_UNEXPECTED))),
        "DisableAutoReconnectComponent" => variant_bool_value(extended.disable_auto_reconnect),
        "EnableLocationRedirection" => variant_bool_value(extended.enable_location_redirection),
        "SelectedMonitors" => variant_bstr(format_selected_monitors(&extended.selected_monitors)),
        "EnableRdsAadAuth" => variant_bool_value(extended.enable_rds_aad_auth),
        "IgnoreCursors" => variant_bool_value(extended.ignore_cursors),
        "HostPoolId" => variant_bstr(extended.host_pool_id.clone()),
        "armPath" => variant_bstr(extended.arm_path.clone()),
        "Workspace Id" => variant_bstr(extended.workspace_id.clone()),
        "AADTenantId" => variant_bstr(extended.aad_tenant_id.clone()),
        "WvdEndpointPool" => variant_bstr(extended.wvd_endpoint_pool.clone()),
        "RDmiResourceProvider" => variant_bstr(extended.rdmi_resource_provider.clone()),
        "RDmiDiagnosticsUrl" => variant_bstr(extended.rdmi_diagnostics_url.clone()),
        "RDmiEHDiscoveryUrl" => variant_bstr(extended.rdmi_eh_discovery_url.clone()),
        "DisableH264HardwareDecode" => variant_bool_value(extended.disable_h264_hardware_decode),
        "EnableMediaOptimizations" => variant_bool_value(extended.enable_media_optimizations),
        "HvSocketEnabled" => variant_bool_value(extended.hv_socket_enabled),
        "HvSocketServiceId" => variant_bstr(extended.hv_socket_service_id.clone()),
        "RedirectTextProcessing" => variant_bool_value(extended.redirect_text_processing),
        "RedirectMultipleAudioDevices" => variant_bool_value(extended.redirect_multiple_audio_devices),
        "SyncServerDefaultAudioDevice" => variant_bool_value(extended.sync_server_default_audio_device),
        "EnableCoreInput" => variant_bool_value(extended.enable_core_input),
        "EndpointFedAuth" => variant_bool_value(extended.endpoint_fed_auth),
        "GatewayCertificateLogonAuthority" => variant_bstr(extended.gateway_certificate_logon_authority.clone()),
        "UseURCP" => variant_bool_value(extended.use_urcp),
        "SuspendHeartbeatCheck" => variant_bool_value(extended.suspend_heartbeat_check),
        "ConnectionBarShowQualityButton" => variant_bool_value(extended.connection_bar_show_quality_button),
        "ShowSessionDiagnostics" => variant_bool_value(extended.show_session_diagnostics),
        "RequestUseNewOutputPresenter" => variant_bool_value(extended.request_use_new_output_presenter),
        "WslgModeEnabled" => variant_bool_value(extended.wslg_mode_enabled),
        "WslgSharedMemoryPath" => variant_bstr(extended.wslg_shared_memory_path.clone()),
        "AppContainerID" => variant_bstr(extended.app_container_id.clone()),
        "EnableVailMonitorConfig" => variant_bool_value(extended.enable_vail_monitor_config),
        "UiaCrossMachineServices" => variant_bool_value(extended.uia_cross_machine_services),
        "UiaRemoteMachineId" => variant_bstr(extended.uia_remote_machine_id.clone()),
        "RemoteApplicationAppID" => variant_bstr(extended.remote_application_app_id.clone()),
        "RemoteApplicationFile" => variant_bstr(extended.remote_application_file.clone()),
        "EnableZoom" => variant_bool_value(extended.enable_zoom),
        "DisableTouchpadAppGestureRemoting" => variant_bool_value(extended.disable_touchpad_app_gesture_remoting),
        "DisableTouchpadGlobalGestureRemoting" => variant_bool_value(extended.disable_touchpad_global_gesture_remoting),
        "PrintingProgressMode" => variant_u32_out(extended.printing_progress_mode),
        "HiDefRemoteAppContainerGUID" => variant_bstr(extended.hidef_remote_app_container_guid.clone()),
        "MultipenRemotingSupported" => variant_bool_value(extended.multipen_remoting_supported),
        "RemoteAppMouseMoveInject" => variant_bool_value(extended.remote_app_mouse_move_inject),
        "RedirectionWarningDialogVersion" => variant_u32_out(extended.redirection_warning_dialog_version),
        "allowed security protocols" => variant_bstr(
            extended
                .allowed_security_protocols
                .as_ref()
                .map(|allowed| allowed.raw.clone())
                .unwrap_or_default(),
        ),
        "RailMode" => variant_bool_value(control.remote_application.borrow().enabled),
        // Like mstscax, zero until the server reports the session with a completed logon, and kept
        // after a disconnect.
        "RemoteSessionId" => variant_u32_out(control.remote_session_id.get()),
        "CorrelationId" => {
            let Ok(id) = control.correlation_id() else {
                return Some(Err(Error::from_hresult(E_FAIL)));
            };
            variant_bstr(format!("{{{id:?}}}").to_ascii_lowercase())
        }
        "EnableFrameBufferRedirection" => variant_bool_value(compatibility.vmconnect.framebuffer_redirection),
        "TSGTransportIsUsed" => variant_bool_value(
            control.using_gateway_transport.get() && control.state.get() == ConnectionState::Connected,
        ),
        "UDPTransportConnected" => variant_bool_value(
            control.udp_transport_connected.get() && control.state.get() == ConnectionState::Connected,
        ),
        _ => return None,
    };
    drop(compatibility);
    trace_host_call(&format!("IMsRdpExtendedSettings::get_{name}"));
    Some(write_out(value, variant))
}

/// Enumerates the local monitors the session mirrors: every monitor, or the `SelectedMonitors` subset.
pub(super) fn local_monitor_topology(control: &Control) -> Result<MonitorTopology> {
    let selected = control.compatibility.borrow().extended.selected_monitors.clone();
    MonitorTopology::from_host_monitors(select_host_monitors(local_host_monitors()?, &selected)?)
}

/// Whether touch input goes to the session over RDPEI rather than to mouse emulation.
pub(super) fn touch_remoting_enabled(control: &Control) -> bool {
    !control.compatibility.borrow().extended.disable_touch_remoting
}

/// Whether the session may reconnect automatically after a network failure.
pub(super) fn auto_reconnect_enabled(control: &Control) -> bool {
    let compatibility = control.compatibility.borrow();
    compatibility.enable_auto_reconnect
        && !compatibility.extended.disable_auto_reconnect
        && !compatibility.extended.remote_guard_mode.is_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(control: &Control, name: &str, mut value: VARIANT) -> Result<()> {
        let result = put_property(control, name, &mut value).unwrap_or_else(|| panic!("{name} is handled"));
        free_owned_bstr_variant(&mut value);
        result
    }

    fn get(control: &Control, name: &str) -> VARIANT {
        let mut value = VARIANT::default();
        get_property(control, name, &mut value)
            .unwrap_or_else(|| panic!("{name} is readable"))
            .unwrap_or_else(|error| panic!("read {name}: {error}"));
        value
    }

    fn get_u32(control: &Control, name: &str) -> u32 {
        let value = get(control, name);
        let header = variant_header(&value);
        assert_eq!(header.vt, VT_UI4, "{name} is a VT_UI4");
        unsafe { header.Anonymous.ulVal }
    }

    fn get_bool(control: &Control, name: &str) -> bool {
        variant_bool(&get(control, name), ptr::null_mut()).expect("a VT_BOOL")
    }

    fn get_string(control: &Control, name: &str) -> String {
        let mut value = get(control, name);
        let string = variant_string(&value, ptr::null_mut()).expect("a VT_BSTR");
        free_owned_bstr_variant(&mut value);
        string
    }

    fn authentication_builder() -> ConfigBuilder {
        ConfigBuilder::new()
            .with_destination(Destination::from_parts("rdp.example.test", 3389))
            .with_username("user")
            .with_password("test-only")
            .with_client_build(10_000)
            .with_client_dir("C:\\")
            .with_client_name("client.example.test")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_certificate_validation(CertificateValidation::Strict)
    }

    #[test]
    fn authentication_properties_select_non_delegating_modes() {
        // oracle: IMsRdpExtendedSettings::Property documents RestrictedLogon and RedirectedAuthentication.
        let control = Control::new();
        put(&control, "RestrictedLogon", variant_bool_value(true)).expect("require Restricted Admin");
        let config = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
            .expect("apply Restricted Admin")
            .build()
            .expect("valid Restricted Admin configuration");
        assert!(config.restricted_admin());
        assert!(get_bool(&control, "DisableCredentialsDelegation"));

        put(&control, "RestrictedLogon", variant_bool_value(false)).expect("clear Restricted Admin");
        put(&control, "RedirectedAuthentication", variant_bool_value(true)).expect("require Remote Credential Guard");
        assert!(!control.compatibility.borrow().enable_auto_reconnect);
        assert!(!auto_reconnect_enabled(&control));
        put(&control, "DisableCredentialsDelegation", variant_bool_value(true)).expect("disable delegation");
        let builder = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
            .expect("apply Remote Credential Guard");
        #[cfg(feature = "extra-channels")]
        {
            let config = builder.build().expect("valid Remote Credential Guard configuration");
            assert_eq!(config.remote_guard_mode(), RemoteGuardMode::Negotiate);
            assert!(!config.restricted_admin());
        }
        #[cfg(not(feature = "extra-channels"))]
        assert!(builder.build().is_err());
        assert!(get_bool(&control, "DisableCredentialsDelegation"));
    }

    #[test]
    fn delegation_cannot_be_disabled_without_a_non_delegating_mode() {
        // oracle: DisableCredentialsDelegation promises that credentials are not sent to the server.
        let control = Control::new();
        put(&control, "DisableCredentialsDelegation", variant_bool_value(true)).expect("stage delegation policy");
        let error = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
            .err()
            .expect("ordinary CredSSP would delegate credentials");
        assert_eq!(error.code(), E_INVALIDARG);

        // oracle: RDM Hyper-V VMConnect sets DisableCredentialsDelegation=true with implicit current-user auth.
        control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, true)
            .expect("VMConnect current-user auth allows DisableCredentialsDelegation")
            .build()
            .expect("valid configuration");
    }

    #[test]
    fn authentication_modes_preserve_client_security_validation() {
        // oracle: ConfigBuilder::with_restricted_admin and with_remote_guard_mode document their exclusions.
        let control = Control::new();
        put(&control, "RestrictedLogon", variant_bool_value(true)).expect("require Restricted Admin");
        put(&control, "RedirectedAuthentication", variant_bool_value(true)).expect("stage conflicting modes");
        assert!(
            control
                .compatibility
                .borrow()
                .extended
                .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
                .expect("defer mode validation to the client")
                .build()
                .is_err()
        );
        put(&control, "RestrictedLogon", variant_bool_value(false)).expect("clear Restricted Admin");
        assert!(
            control
                .compatibility
                .borrow()
                .extended
                .apply_authentication(
                    authentication_builder()
                        .with_certificate_validation(CertificateValidation::DangerouslyAcceptInvalidCertificate),
                    None,
                    "client.example.test",
                    None,
                    false,
                )
                .expect("defer TLS policy validation to the client")
                .build()
                .is_err()
        );
    }

    #[test]
    fn authentication_and_proxy_properties_are_fixed_before_connecting() {
        // oracle: IMsRdpExtendedSettings::Property marks these as immutable after connecting.
        let control = Control::new();
        control.compatibility.borrow_mut().connection_settings_sealed = true;
        for name in [
            "RestrictedLogon",
            "RedirectedAuthentication",
            "DisableCredentialsDelegation",
            "RDGIsKDCProxy",
        ] {
            let error = put(&control, name, variant_bool_value(true)).expect_err("settings are sealed");
            assert_eq!(error.code(), E_UNEXPECTED, "{name}");
        }
        for name in ["KDCProxyName", "KDCProxyURL"] {
            let error = put(&control, name, variant_bstr(String::new())).expect_err("settings are sealed");
            assert_eq!(error.code(), E_UNEXPECTED, "{name}");
        }
        assert_eq!(control.compatibility.borrow().extended, ExtendedSettings::default());
    }

    #[test]
    fn unmodified_proxy_settings_preserve_the_rpc_kerberos_source() {
        // oracle: explicit RPC Kerberos configuration remains authoritative without a COM proxy override.
        use ironrdp_connector::credssp::KerberosConfig;
        let kerberos = KerberosConfig::new_with_kdc_url(
            Some("tcp://kdc.example.test:88".to_owned()),
            "rpc-client.example.test".to_owned(),
        )
        .expect("valid RPC Kerberos configuration");
        let config = ExtendedSettings::default()
            .apply_authentication(
                authentication_builder(),
                Some(kerberos),
                "client.example.test",
                None,
                false,
            )
            .expect("preserve Kerberos")
            .build()
            .expect("valid Kerberos configuration");
        let kerberos = config.kerberos_config().expect("RPC Kerberos remains configured");
        assert_eq!(kerberos.hostname, "rpc-client.example.test");
        let ironrdp_connector::credssp::KdcResolution::KdcUrl(Some(url)) = &kerberos.kdc_resolution else {
            panic!("the RPC KDC remains configured");
        };
        assert_eq!(url.as_str(), "tcp://kdc.example.test:88");
    }

    #[test]
    fn explicit_kdc_proxy_url_takes_precedence_and_can_be_cleared() {
        // oracle: ConfigBuilder's kdcproxyurl/kdcproxyname resolution prefers the explicit URL.
        use ironrdp_connector::credssp::KdcResolution;
        let control = Control::new();
        put(&control, "KDCProxyName", variant_bstr("kdc.example.test".to_owned())).expect("select a proxy name");
        put(
            &control,
            "kdcproxyurl",
            variant_bstr("https://proxy.example.test/custom-proxy".to_owned()),
        )
        .expect("select an explicit proxy URL");
        let config = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
            .expect("apply the proxy")
            .build()
            .expect("valid proxy configuration");
        let KdcResolution::KdcUrl(Some(url)) =
            &config.kerberos_config().expect("Kerberos is configured").kdc_resolution
        else {
            panic!("the explicit proxy is configured");
        };
        assert_eq!(url.as_str(), "https://proxy.example.test/custom-proxy");
        assert_eq!(get_string(&control, "KDCProxyURL"), url.as_str());
        put(&control, "KDCProxyURL", variant_bstr(String::new())).expect("clear the explicit URL");
        let config = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
            .expect("fall back to the proxy name")
            .build()
            .expect("valid proxy configuration");
        let KdcResolution::KdcUrl(Some(url)) =
            &config.kerberos_config().expect("Kerberos is configured").kdc_resolution
        else {
            panic!("the proxy name is configured");
        };
        assert_eq!(url.as_str(), "https://kdc.example.test/KdcProxy");
    }

    #[test]
    fn kdc_proxy_overrides_resolution_without_discarding_rpc_hostname() {
        // oracle: KDCProxyName names the KDC proxy; an existing Kerberos computer identity is independent.
        use ironrdp_connector::credssp::{KdcResolution, KerberosConfig};
        let control = Control::new();
        put(&control, "KDCProxyName", variant_bstr("kdc.example.test".to_owned())).expect("select a proxy");
        let kerberos = KerberosConfig::new_with_iakerb("rpc-client.example.test".to_owned());
        let config = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(
                authentication_builder(),
                Some(kerberos),
                "client.example.test",
                None,
                false,
            )
            .expect("merge the proxy")
            .build()
            .expect("valid Kerberos configuration");
        let kerberos = config.kerberos_config().expect("Kerberos remains configured");
        assert_eq!(kerberos.hostname, "rpc-client.example.test");
        let KdcResolution::KdcUrl(Some(url)) = &kerberos.kdc_resolution else {
            panic!("the explicit proxy replaces IAKerb");
        };
        assert_eq!(url.as_str(), "https://kdc.example.test/KdcProxy");
        assert_eq!(get_string(&control, "KDCProxyName"), "kdc.example.test");

        // oracle: reference MsRdpEx dll/RdpSettings.cpp accepts host:port:path in KDCProxyName.
        put(
            &control,
            "KDCProxyName",
            variant_bstr("kdc.example.test:8443:custom/KdcProxy".to_owned()),
        )
        .expect("accept MsRdpEx host:port:path");
        let config = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
            .expect("apply host:port:path proxy")
            .build()
            .expect("valid host:port:path configuration");
        let KdcResolution::KdcUrl(Some(url)) =
            &config.kerberos_config().expect("Kerberos is configured").kdc_resolution
        else {
            panic!("host:port:path proxy is configured");
        };
        assert_eq!(url.as_str(), "https://kdc.example.test:8443/custom/KdcProxy");
    }

    #[test]
    fn rd_gateway_kdc_proxy_requires_an_effective_gateway() {
        // oracle: RDGIsKDCProxy selects the RD Gateway as the KDC proxy, never a discarded flag.
        use ironrdp_connector::credssp::KdcResolution;
        let control = Control::new();
        put(&control, "RDGIsKDCProxy", variant_bool_value(true)).expect("select the gateway");
        let error = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
            .err()
            .expect("no gateway is configured");
        assert_eq!(error.code(), E_INVALIDARG);
        let config = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(
                authentication_builder(),
                None,
                "client.example.test",
                Some("gateway.example.test:4443"),
                false,
            )
            .expect("use the gateway")
            .build()
            .expect("valid proxy configuration");
        let KdcResolution::KdcUrl(Some(url)) =
            &config.kerberos_config().expect("Kerberos is configured").kdc_resolution
        else {
            panic!("the gateway becomes the KDC proxy");
        };
        assert_eq!(url.as_str(), "https://gateway.example.test:4443/KdcProxy");
    }

    #[test]
    fn explicit_kdc_proxy_overrides_gateway_fallback() {
        // oracle: explicit KDC proxy settings take precedence over the gateway fallback.
        use ironrdp_connector::credssp::KdcResolution;

        let control = Control::new();
        put(&control, "RDGIsKDCProxy", variant_bool_value(true)).unwrap();
        put(
            &control,
            "KDCProxyName",
            variant_bstr("explicit.example.test".to_owned()),
        )
        .unwrap();
        let config = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(
                authentication_builder(),
                None,
                "client.example.test",
                Some("gateway.example.test"),
                false,
            )
            .unwrap()
            .build()
            .unwrap();
        let KdcResolution::KdcUrl(Some(url)) = &config.kerberos_config().unwrap().kdc_resolution else {
            panic!("an explicit KDC proxy must be configured");
        };
        assert_eq!(url.as_str(), "https://explicit.example.test/KdcProxy");

        put(
            &control,
            "KDCProxyURL",
            variant_bstr("https://explicit.example.test/custom-proxy".to_owned()),
        )
        .unwrap();
        let config = control
            .compatibility
            .borrow()
            .extended
            .apply_authentication(authentication_builder(), None, "client.example.test", None, false)
            .unwrap()
            .build()
            .unwrap();
        let KdcResolution::KdcUrl(Some(url)) = &config.kerberos_config().unwrap().kdc_resolution else {
            panic!("an explicit KDC proxy URL must be configured");
        };
        assert_eq!(url.as_str(), "https://explicit.example.test/custom-proxy");
    }

    #[test]
    fn kdc_proxy_rejects_secret_bearing_and_malformed_values_without_retaining_them() {
        // oracle: proxy properties are readable configuration, not a credential transport.
        let control = Control::new();
        for value in [
            "https://user:secret@kdc.example.test/KdcProxy",
            "https://kdc.example.test/KdcProxy?token=secret",
            "http://kdc.example.test/KdcProxy",
            "not a URL",
        ] {
            let error = put(&control, "KDCProxyURL", variant_bstr(value.to_owned())).expect_err("invalid proxy URL");
            assert_eq!(error.code(), E_INVALIDARG);
            assert!(!error.message().contains("secret"));
            assert_eq!(get_string(&control, "KDCProxyURL"), "");
        }
        let error = put(
            &control,
            "KDCProxyName",
            variant_bstr("user:secret@kdc.example.test".to_owned()),
        )
        .expect_err("a proxy name is not a credential container");
        assert_eq!(error.code(), E_INVALIDARG);
        assert_eq!(get_string(&control, "KDCProxyName"), "");
    }

    fn host_monitor(left: i32, width: i32, primary: bool, attributes: MonitorAttributes) -> HostMonitor {
        HostMonitor {
            rect: RECT {
                left,
                top: 0,
                right: left + width,
                bottom: 1_080,
            },
            primary,
            attributes,
        }
    }

    #[test]
    fn readme_lists_every_mstscax_extended_property() {
        let readme = include_str!("../README.md");
        for name in MSTSCAX_PUT_PROPERTY_NAMES.iter().chain(MSTSCAX_GET_ONLY_PROPERTY_NAMES) {
            assert!(
                readme.contains(&format!("| `{name}` |")),
                "the README extended property table lists `{name}`"
            );
        }
    }

    #[test]
    fn display_properties_round_trip_with_mstscax_types() {
        let control = Control::new();
        assert_eq!(get_u32(&control, "DesktopScaleFactor"), 100);
        assert_eq!(get_u32(&control, "DeviceScaleFactor"), 100);

        put(&control, "DesktopScaleFactor", variant_u32_out(150)).expect("set the desktop scale factor");
        put(&control, "DeviceScaleFactor", variant_u32_out(140)).expect("set the device scale factor");
        put(&control, "PhysicalDesktopWidth", variant_u32_out(600)).expect("set the physical width");
        put(&control, "PhysicalDesktopHeight", variant_i32(340)).expect("accept VT_I4 from scripting hosts");
        put(&control, "DesktopOrientation", variant_u32_out(270)).expect("set the orientation");

        assert_eq!(get_u32(&control, "DesktopScaleFactor"), 150);
        assert_eq!(get_u32(&control, "DeviceScaleFactor"), 140);
        assert_eq!(get_u32(&control, "PhysicalDesktopWidth"), 600);
        assert_eq!(get_u32(&control, "PhysicalDesktopHeight"), 340);
        assert_eq!(get_u32(&control, "DesktopOrientation"), 270);
        let compatibility = control.compatibility.borrow();
        assert_eq!(compatibility.desktop_scale_factor, Some(150));
        assert_eq!(compatibility.extended.physical_desktop_size(), Some((600, 340)));
        assert_eq!(
            compatibility.extended.desktop_orientation,
            Some(ironrdp_pdu::gcc::MonitorOrientation::PortraitFlipped)
        );
    }

    #[test]
    fn display_properties_reject_values_the_protocol_cannot_carry() {
        let control = Control::new();
        for (name, value) in [
            ("DesktopScaleFactor", 99),
            ("DesktopScaleFactor", 501),
            ("DeviceScaleFactor", 125),
            ("DesktopOrientation", 45),
            ("MaximumTouchContacts", 0),
            ("MaximumTouchContacts", 257),
        ] {
            let error = put(&control, name, variant_u32_out(value)).expect_err("an out-of-range value");
            assert_eq!(error.code(), E_INVALIDARG, "{name} = {value}");
        }
        let error = put(&control, "PhysicalDesktopWidth", variant_i32(-1)).expect_err("a negative value");
        assert_eq!(error.code(), E_INVALIDARG);
        let error =
            put(&control, "DesktopScaleFactor", variant_bstr("150".to_owned())).expect_err("a string is not a scale");
        assert_eq!(error.code(), DISP_E_TYPEMISMATCH);
        assert_eq!(control.compatibility.borrow().extended, ExtendedSettings::default());
        assert_eq!(control.compatibility.borrow().desktop_scale_factor, None);
    }

    #[test]
    fn connection_properties_are_fixed_once_connected() {
        let control = Control::new();
        control.state.set(ConnectionState::Connected);
        for name in ["DesktopScaleFactor", "MaximumTouchContacts", "PhysicalDesktopWidth"] {
            let error = put(&control, name, variant_u32_out(100)).expect_err("connected");
            assert_eq!(error.code(), E_UNEXPECTED, "{name}");
        }
        let error = put(&control, "EnableLocationRedirection", variant_bool_value(false)).expect_err("connected");
        assert_eq!(error.code(), E_UNEXPECTED);

        // Touch remoting and automatic reconnection are read while the session runs.
        put(&control, "DisableTouchRemoting", variant_bool_value(true)).expect("disable touch remoting");
        assert!(!touch_remoting_enabled(&control));
        assert!(get_bool(&control, "DisableTouchRemoting"));
        put(&control, "DisableAutoReconnectComponent", variant_bool_value(true)).expect("disable reconnection");
        assert!(!auto_reconnect_enabled(&control));
        assert!(get_bool(&control, "DisableAutoReconnectComponent"));
    }

    #[test]
    fn redirection_and_input_properties_round_trip() {
        let control = Control::new();
        assert!(get_bool(&control, "EnableLocationRedirection"));
        assert_eq!(get_u32(&control, "MaximumTouchContacts"), 10);

        put(&control, "EnableLocationRedirection", variant_bool_value(false)).expect("disable location");
        put(&control, "MaximumTouchContacts", variant_u32_out(20)).expect("raise the contact limit");
        put(
            &control,
            "AudioPlaybackDevice",
            variant_bstr("{0.0.0.00000000}.{1d2e3f40-0000-0000-0000-000000000000}".to_owned()),
        )
        .expect("select a playback endpoint");
        put(&control, "AudioCaptureDevice", variant_bstr("Headset".to_owned())).expect("select a capture device");

        assert!(!get_bool(&control, "EnableLocationRedirection"));
        assert_eq!(get_u32(&control, "MaximumTouchContacts"), 20);
        assert_eq!(
            get_string(&control, "AudioPlaybackDevice"),
            "{0.0.0.00000000}.{1d2e3f40-0000-0000-0000-000000000000}"
        );
        assert_eq!(get_string(&control, "AudioCaptureDevice"), "Headset");
        assert!(touch_remoting_enabled(&control));
        assert!(auto_reconnect_enabled(&control));
    }

    #[test]
    fn unimplemented_behaviors_are_refused_rather_than_ignored() {
        let control = Control::new();
        put(&control, "RequestSessionId", variant_bool_value(true)).expect("the session ID is always requested");
        let error = put(&control, "RequestSessionId", variant_bool_value(false)).expect_err("cannot opt out");
        assert_eq!(error.code(), E_NOTIMPL);
        for name in ["ManualClipboardSyncEnabled", "ShowConnectionInformation"] {
            put(&control, name, variant_bool_value(false)).expect("the default behavior");
            let error = put(&control, name, variant_bool_value(true)).expect_err("not implemented");
            assert_eq!(error.code(), E_NOTIMPL, "{name}");
            assert!(!get_bool(&control, name));
        }
        assert!(get_bool(&control, "RequestSessionId"));
        assert!(!get_bool(&control, "UDPTransportConnected"));
        assert!(!get_bool(&control, "RailMode"));
        control.remote_application.borrow_mut().enabled = true;
        assert!(get_bool(&control, "RailMode"));

        let mut value = variant_bool_value(true);
        assert!(put_property(&control, "RailMode", &mut value).is_none());
        put(&control, "EnableFrameBufferRedirection", variant_bool_value(true)).unwrap();
        assert!(get_bool(&control, "EnableFrameBufferRedirection"));
        assert!(get_property(&control, "ServerSupportsEdgeActions", &mut value).is_none());
    }

    #[test]
    fn hardware_mode_does_not_claim_acceleration() {
        let control = Control::new();
        // oracle: spec Microsoft Learn "Common HRESULT values" §listing-of-common-hresult-values (E_NOTIMPL).
        // The software renderer cannot enable acceleration (Devolutions/IronRDP#2872, BREAKING CHANGE).
        let error = put(&control, "EnableHardwareMode", variant_bool_value(true)).unwrap_err();
        assert_eq!(error.code(), E_NOTIMPL);
        // oracle: reference mstscax.dll 10.0.26100 write-only Boolean behavior (Devolutions/IronRDP#2614).
        control.state.set(ConnectionState::Connected);
        put(&control, "EnableHardwareMode", variant_bool_value(false)).expect("accepted while connected");
        let error = put(&control, "EnableHardwareMode", variant_i32(1)).expect_err("not a Boolean");
        assert_eq!(error.code(), E_FAIL);
        let mut value = VARIANT::default();
        let error = get_property(&control, "EnableHardwareMode", &mut value)
            .expect("handled")
            .expect_err("write-only");
        assert_eq!(error.code(), E_UNEXPECTED);
    }

    #[test]
    fn remote_session_id_follows_the_current_connection() {
        let control = Control::new();
        assert_eq!(get_u32(&control, "RemoteSessionId"), 0);

        control.connection_generation.set(7);
        control.events.events.lock().expect("event queue is available").extend([
            WorkerEvent::RemoteSessionId {
                generation: 6,
                session_id: 9,
            },
            WorkerEvent::RemoteSessionId {
                generation: 7,
                session_id: 3,
            },
        ]);
        control.dispatch_pending_events();
        assert_eq!(get_u32(&control, "RemoteSessionId"), 3);

        let mut value = variant_u32_out(4);
        assert!(put_property(&control, "RemoteSessionId", &mut value).is_none());
    }

    #[test]
    fn extended_settings_interface_dispatches_mstscax_names() {
        let control: IMsRdpClient10 = Control::new().into();
        let extended = control
            .cast::<IMsRdpExtendedSettings>()
            .expect("control supports IMsRdpExtendedSettings");
        let mut value = variant_bstr("1;0".to_owned());
        unsafe { extended.put_Property(BSTR::from("selectedmonitors").as_ptr(), &mut value) }
            .expect("names are case-insensitive");
        free_owned_bstr_variant(&mut value);
        let mut value = VARIANT::default();
        unsafe { extended.get_Property(BSTR::from("SelectedMonitors").as_ptr(), &mut value) }
            .expect("read the monitor selection");
        assert_eq!(variant_string(&value, ptr::null_mut()).expect("a VT_BSTR"), "1,0");
        free_owned_bstr_variant(&mut value);

        let mut value = variant_bool_value(true);
        let error = unsafe { extended.put_Property(BSTR::from("EnableRemoteEdgeBar").as_ptr(), &mut value) }
            .expect_err("unsupported names are refused");
        assert_eq!(error.code(), E_NOTIMPL);
    }

    #[test]
    fn selected_monitors_parse_like_mstsc() {
        assert_eq!(parse_selected_monitors("").expect("empty"), Vec::<u32>::new());
        assert_eq!(
            parse_selected_monitors(" 2; 0,1 ,0").expect("mixed separators"),
            vec![2, 0, 1]
        );
        assert_eq!(
            parse_selected_monitors("1,a").expect_err("not an index").code(),
            E_INVALIDARG
        );
        assert_eq!(format_selected_monitors(&[2, 0, 1]), "2,0,1");
    }

    #[test]
    fn selected_monitors_keep_the_subset_and_promote_a_primary() {
        let monitors = || {
            vec![
                host_monitor(0, 1_920, true, MonitorAttributes::default()),
                host_monitor(1_920, 1_280, false, MonitorAttributes::default()),
                host_monitor(3_200, 1_600, false, MonitorAttributes::default()),
            ]
        };

        assert_eq!(
            select_host_monitors(monitors(), &[]).expect("every monitor"),
            monitors()
        );

        // The primary monitor is not selected: the first listed monitor that exists takes its place.
        let selected = select_host_monitors(monitors(), &[7, 2, 1]).expect("two monitors");
        assert_eq!(selected.len(), 2);
        assert!(!selected[0].primary);
        assert!(selected[1].primary);
        let topology = MonitorTopology::from_host_monitors(selected).expect("a valid topology");
        assert_eq!((topology.desktop_width, topology.desktop_height), (2_880, 1_080));
        assert!(topology.monitors[1].flags.contains(MonitorFlags::PRIMARY));
        assert_eq!((topology.monitors[1].left, topology.monitors[1].top), (0, 0));
        assert_eq!(topology.monitors[0].left, -1_280);

        let error = select_host_monitors(monitors(), &[5]).expect_err("no such monitor");
        assert_eq!(error.code(), E_INVALIDARG);
    }

    #[test]
    fn client_monitor_extended_data_follows_each_monitor() {
        let topology = MonitorTopology::from_host_monitors(vec![
            host_monitor(0, 1_920, true, MonitorAttributes::default()),
            host_monitor(
                1_920,
                1_080,
                false,
                MonitorAttributes {
                    desktop_scale_factor: 150,
                    orientation: MonitorOrientation::Portrait,
                },
            ),
        ])
        .expect("a valid topology");

        let data = client_monitor_extended_data(&topology, None, None);
        let monitors = &data.extended_monitors_info;
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].orientation, ironrdp_pdu::gcc::MonitorOrientation::Landscape);
        assert_eq!(
            (monitors[0].desktop_scale_factor, monitors[0].device_scale_factor),
            (100, 100)
        );
        assert_eq!(monitors[1].orientation, ironrdp_pdu::gcc::MonitorOrientation::Portrait);
        assert_eq!(
            (monitors[1].desktop_scale_factor, monitors[1].device_scale_factor),
            (150, 140)
        );
        assert_eq!((monitors[1].physical_width, monitors[1].physical_height), (0, 0));

        let data = client_monitor_extended_data(&topology, Some(200), Some(DeviceScaleFactor::Scale100Percent));
        assert!(
            data.extended_monitors_info
                .iter()
                .all(|monitor| (monitor.desktop_scale_factor, monitor.device_scale_factor) == (200, 100))
        );
    }

    #[test]
    fn audio_endpoints_select_wasapi_devices() {
        assert_eq!(audio_device_selector(""), None);
        assert_eq!(
            audio_device_selector("{0.0.1.00000000}.{guid}").as_deref(),
            Some("wasapi:{0.0.1.00000000}.{guid}")
        );
        assert_eq!(audio_device_selector("Headset").as_deref(), Some("Headset"));
    }

    #[test]
    fn correlation_id_and_tsg_transport_properties_track_session_state() {
        // oracle: reference mstscax.dll IMsRdpExtendedSettings CorrelationId and TSGTransportIsUsed.
        let control = Control::new();
        assert!(!get_bool(&control, "TSGTransportIsUsed"));
        control.using_gateway_transport.set(true);
        assert!(!get_bool(&control, "TSGTransportIsUsed"));
        control.state.set(ConnectionState::Connected);
        assert!(get_bool(&control, "TSGTransportIsUsed"));
        control.state.set(ConnectionState::Disconnected);

        put(
            &control,
            "CorrelationId",
            variant_bstr("{12345678-1234-1234-1234-1234567890ab}".to_owned()),
        )
        .expect("set CorrelationId");
        assert_eq!(
            get_string(&control, "CorrelationId"),
            "{12345678-1234-1234-1234-1234567890ab}"
        );
        assert_eq!(
            control.correlation_id().expect("read GUID"),
            GUID::try_from("12345678-1234-1234-1234-1234567890ab").expect("valid GUID")
        );
        let invalid = put(&control, "CorrelationId", variant_bstr("not-a-guid".to_owned())).unwrap_err();
        assert_eq!(invalid.code(), E_INVALIDARG);
    }

    #[test]
    fn allowed_security_protocols_and_live_udp_transport_state_match_mstscax() {
        // oracle: reference mstscax.dll CTSX224Filter::GetAllowedSecurityProtocols and UDPTransportConnected.
        let control = Control::new();
        assert_eq!(get_string(&control, "allowed security protocols"), "");

        put(&control, "allowed security protocols", variant_bstr("TLS".to_owned())).expect("TLS only");
        assert_eq!(
            control
                .compatibility
                .borrow()
                .extended
                .resolve_security_protocols(None, None)
                .expect("resolve TLS"),
            (Some(false), Some(true))
        );

        put(
            &control,
            "allowed security protocols",
            variant_bstr("CredSSP".to_owned()),
        )
        .expect("CredSSP only");
        assert_eq!(
            control
                .compatibility
                .borrow()
                .extended
                .resolve_security_protocols(Some(false), None)
                .expect("resolve CredSSP"),
            (Some(true), Some(false))
        );

        put(
            &control,
            "allowed security protocols",
            variant_bstr("RDSTLS".to_owned()),
        )
        .expect("store RDSTLS");
        assert_eq!(
            control
                .compatibility
                .borrow()
                .extended
                .resolve_security_protocols(None, None)
                .expect_err("RDSTLS-only unsupported")
                .code(),
            E_NOTIMPL
        );

        put(&control, "allowed security protocols", variant_bstr("*".to_owned())).expect("wildcard");
        assert_eq!(
            control
                .compatibility
                .borrow()
                .extended
                .resolve_security_protocols(Some(false), Some(true))
                .expect("wildcard preserves explicit flags"),
            (Some(false), Some(true))
        );

        let too_long = put(&control, "allowed security protocols", variant_bstr("A".repeat(257))).unwrap_err();
        assert_eq!(too_long.code(), E_INVALIDARG);

        control.state.set(ConnectionState::Connected);
        control.connection_generation.set(3);
        assert!(!get_bool(&control, "UDPTransportConnected"));
        control
            .events
            .events
            .lock()
            .expect("event queue")
            .push(WorkerEvent::UdpTransportConnected {
                generation: 3,
                connected: true,
            });
        control.dispatch_pending_events();
        assert!(get_bool(&control, "UDPTransportConnected"));
        control
            .events
            .events
            .lock()
            .expect("event queue")
            .push(WorkerEvent::UdpTransportConnected {
                generation: 3,
                connected: false,
            });
        control.dispatch_pending_events();
        assert!(!get_bool(&control, "UDPTransportConnected"));
    }

    #[test]
    fn avd_rdmi_core_properties_and_ignore_cursors_round_trip() {
        // oracle: RDM embedded RDP host CoreProperties AVD/RDMI properties and reference mstscax.dll IgnoreCursors.
        let control = Control::new();
        put(&control, "HostPoolId", variant_bstr("hp-123".to_owned())).expect("HostPoolId");
        put(&control, "armPath", variant_bstr("/subscriptions/sub/rg/hp".to_owned())).expect("armPath");
        put(&control, "Workspace Id", variant_bstr("ws-456".to_owned())).expect("Workspace Id");
        put(&control, "AADTenantId", variant_bstr("tenant-guid".to_owned())).expect("AADTenantId");
        put(
            &control,
            "WvdEndpointPool",
            variant_bstr("https://rdweb.wvd.microsoft.com".to_owned()),
        )
        .expect("WvdEndpointPool");
        put(&control, "RDmiResourceProvider", variant_bstr("rdmi".to_owned())).expect("RDmiResourceProvider");
        put(
            &control,
            "RDmiDiagnosticsUrl",
            variant_bstr("https://diag.example".to_owned()),
        )
        .expect("RDmiDiagnosticsUrl");
        put(
            &control,
            "RDmiEHDiscoveryUrl",
            variant_bstr("https://geo.example".to_owned()),
        )
        .expect("RDmiEHDiscoveryUrl");
        put(&control, "EnableRdsAadAuth", variant_bool_value(true)).expect("EnableRdsAadAuth");

        assert_eq!(get_string(&control, "HostPoolId"), "hp-123");
        assert_eq!(get_string(&control, "armPath"), "/subscriptions/sub/rg/hp");
        assert_eq!(get_string(&control, "Workspace Id"), "ws-456");
        assert_eq!(get_string(&control, "AADTenantId"), "tenant-guid");
        assert_eq!(
            get_string(&control, "WvdEndpointPool"),
            "https://rdweb.wvd.microsoft.com"
        );
        assert_eq!(get_string(&control, "RDmiResourceProvider"), "rdmi");
        assert_eq!(get_string(&control, "RDmiDiagnosticsUrl"), "https://diag.example");
        assert_eq!(get_string(&control, "RDmiEHDiscoveryUrl"), "https://geo.example");
        assert!(get_bool(&control, "EnableRdsAadAuth"));

        control.state.set(ConnectionState::Connected);
        control.replace_pointer(crate::cursor::Pointer::Hidden);
        assert!(!get_bool(&control, "IgnoreCursors"));
        put(&control, "IgnoreCursors", variant_bool_value(true)).expect("IgnoreCursors while connected");
        assert!(get_bool(&control, "IgnoreCursors"));
        assert!(matches!(*control.pointer.borrow(), crate::cursor::Pointer::Default));
    }

    #[test]
    fn media_and_hvsocket_extended_properties_round_trip_and_resolve_transport() {
        // oracle: reference mstscax.dll IMsRdpExtendedSettings accepts DisableH264HardwareDecode,
        // EnableMediaOptimizations, HvSocketEnabled, and HvSocketServiceId before connect.
        let control = Control::new();
        assert!(!get_bool(&control, "DisableH264HardwareDecode"));
        assert!(!get_bool(&control, "EnableMediaOptimizations"));
        assert!(!get_bool(&control, "HvSocketEnabled"));
        assert_eq!(get_string(&control, "HvSocketServiceId"), "");

        put(&control, "DisableH264HardwareDecode", variant_bool_value(true)).expect("DisableH264HardwareDecode");
        put(&control, "EnableMediaOptimizations", variant_bool_value(true)).expect("EnableMediaOptimizations");
        put(&control, "HvSocketEnabled", variant_bool_value(true)).expect("HvSocketEnabled");
        assert!(get_bool(&control, "DisableH264HardwareDecode"));
        assert!(get_bool(&control, "EnableMediaOptimizations"));
        assert!(get_bool(&control, "HvSocketEnabled"));

        let missing_service_id = active_x_transport(&control.settings.borrow(), &control.compatibility.borrow(), None);
        assert_eq!(
            missing_service_id.err().expect("missing service id").code(),
            E_INVALIDARG
        );

        put(
            &control,
            "HvSocketServiceId",
            variant_bstr("00000d3d-facb-11e6-bd58-64006a7986d3".to_owned()),
        )
        .expect("HvSocketServiceId");
        assert_eq!(
            get_string(&control, "HvSocketServiceId"),
            "00000d3d-facb-11e6-bd58-64006a7986d3"
        );
        let transport = active_x_transport(&control.settings.borrow(), &control.compatibility.borrow(), None)
            .expect("HvSocket transport")
            .expect("transport present");
        assert!(matches!(
            transport,
            ActiveXTransport::HvSocket { ref service_id }
                if service_id == "00000d3d-facb-11e6-bd58-64006a7986d3"
        ));

        control.state.set(ConnectionState::Connected);
        assert_eq!(
            put(&control, "HvSocketEnabled", variant_bool_value(false))
                .expect_err("immutable while connected")
                .code(),
            E_UNEXPECTED
        );
    }

    #[test]
    fn audio_endpoints_text_input_core_input_and_session_metadata_round_trip() {
        // oracle: reference mstscax.dll IMsRdpExtendedSettings and Windows App channel toggles.
        let control = Control::new();
        for name in [
            "RedirectTextProcessing",
            "RedirectMultipleAudioDevices",
            "SyncServerDefaultAudioDevice",
            "EnableCoreInput",
            "EndpointFedAuth",
            "UseURCP",
            "SuspendHeartbeatCheck",
            "ConnectionBarShowQualityButton",
            "ShowSessionDiagnostics",
        ] {
            assert!(!get_bool(&control, name), "{name} defaults false");
            put(&control, name, variant_bool_value(true)).expect(name);
            assert!(get_bool(&control, name), "{name} reads true");
        }
        put(
            &control,
            "GatewayCertificateLogonAuthority",
            variant_bstr("https://login.microsoftonline.com/common".to_owned()),
        )
        .expect("GatewayCertificateLogonAuthority");
        assert_eq!(
            get_string(&control, "GatewayCertificateLogonAuthority"),
            "https://login.microsoftonline.com/common"
        );
    }

    #[test]
    fn rdm_msrdc_wslg_vail_and_uia_extended_properties_round_trip() {
        // oracle: RDM embedded RDP host RequestUseNewOutputPresenter and reference mstscax.dll IMsRdpExtendedSettings.
        let control = Control::new();
        for name in [
            "RequestUseNewOutputPresenter",
            "WslgModeEnabled",
            "EnableVailMonitorConfig",
            "UiaCrossMachineServices",
            "EnableZoom",
            "DisableTouchpadAppGestureRemoting",
            "DisableTouchpadGlobalGestureRemoting",
            "MultipenRemotingSupported",
            "RemoteAppMouseMoveInject",
        ] {
            assert!(!get_bool(&control, name), "{name} defaults false");
            put(&control, name, variant_bool_value(true)).expect(name);
            assert!(get_bool(&control, name), "{name} reads true");
        }
        for (name, val) in [
            ("WslgSharedMemoryPath", r"\\wsl$\shared"),
            ("AppContainerID", "app-container-1"),
            ("UiaRemoteMachineId", "machine-guid"),
            ("RemoteApplicationAppID", "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"),
            ("RemoteApplicationFile", r"C:\docs\readme.txt"),
            ("HiDefRemoteAppContainerGUID", "{01234567-89ab-cdef-0123-456789abcdef}"),
        ] {
            put(&control, name, variant_bstr(val.to_owned())).expect(name);
            assert_eq!(get_string(&control, name), val);
        }
        put(&control, "PrintingProgressMode", variant_u32_out(2)).expect("PrintingProgressMode");
        assert_eq!(get_u32(&control, "PrintingProgressMode"), 2);
        put(&control, "RedirectionWarningDialogVersion", variant_u32_out(1)).expect("RedirectionWarningDialogVersion");
        assert_eq!(get_u32(&control, "RedirectionWarningDialogVersion"), 1);
    }
}
