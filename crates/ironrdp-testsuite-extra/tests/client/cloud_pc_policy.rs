use std::io;

use ironrdp_client::camera::CameraConfig;
use ironrdp_client::cloud_pc_policy::{CloudPcLaunchMode, CloudPcRedirectionPolicy};
use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination, DriveRedirection};
use ironrdp_client::usb::UsbRedirectionConfig;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;

const VALUE_NAMES: [&str; 9] = [
    "AllowClipboardRedirection",
    "AllowPrinterRedirection",
    "AllowLocalHardDriveRedirection",
    "AllowMicrophoneRedirection",
    "AllowLocationRedirection",
    "AllowCameraRedirection",
    "AllowSmartCardRedirection",
    "AllowUSBPortsRedirection",
    "AllowCOMPortsRedirection",
];

type Row = (&'static str, fn(&CloudPcRedirectionPolicy) -> bool);

fn forbid_all() -> CloudPcRedirectionPolicy {
    CloudPcRedirectionPolicy::from_values(|_| Ok(Some(0))).expect("no lookup error")
}

/// A configuration that redirects every class the policy covers.
fn redirecting_builder() -> ConfigBuilder {
    ConfigBuilder::new()
        .with_destination(Destination::new("cloudpc.example:3389").unwrap())
        .with_username("user")
        .with_password("password")
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_clipboard(ClipboardType::Enable)
        .with_printers(true)
        .with_easy_print(true)
        .with_drive_redirection(DriveRedirection::all())
        .with_ports(true)
        .with_audio_capture(true)
        .with_location_redirection(true)
        .with_cameras(CameraConfig {
            redirect_all: true,
            ..CameraConfig::default()
        })
        .with_usb_redirection(Some(UsbRedirectionConfig {
            all: true,
            ..UsbRedirectionConfig::default()
        }))
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch redirection policy (a missing value allows the redirection)
#[test]
fn missing_values_allow_every_redirection() {
    let policy = CloudPcRedirectionPolicy::from_values(|_| Ok(None)).expect("no lookup error");

    assert_eq!(
        policy,
        CloudPcRedirectionPolicy {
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
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch redirection policy (only a value of 0 forbids its row)
#[test]
fn each_zero_value_forbids_only_its_redirection() {
    let allowed = CloudPcRedirectionPolicy::from_values(|_| Ok(Some(1))).expect("no lookup error");
    let forbidden = |name: &str| {
        CloudPcRedirectionPolicy::from_values(|n| Ok(Some(if n == name { 0 } else { 2 }))).expect("no lookup error")
    };

    assert_eq!(allowed, CloudPcRedirectionPolicy::default());
    let rows: [Row; 9] = [
        (VALUE_NAMES[0], |p| p.clipboard),
        (VALUE_NAMES[1], |p| p.printers),
        (VALUE_NAMES[2], |p| p.drives),
        (VALUE_NAMES[3], |p| p.microphone),
        (VALUE_NAMES[4], |p| p.location),
        (VALUE_NAMES[5], |p| p.camera),
        (VALUE_NAMES[6], |p| p.smart_card),
        (VALUE_NAMES[7], |p| p.usb),
        (VALUE_NAMES[8], |p| p.com_ports),
    ];
    for (name, field) in rows {
        let policy = forbidden(name);
        assert!(!field(&policy), "{name} = 0 must forbid its redirection");
        let forbidden_count = rows.iter().filter(|(_, f)| !f(&policy)).count();
        assert_eq!(forbidden_count, 1, "{name} = 0 must forbid nothing else");
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch redirection policy (any other read error fails the launch)
#[test]
fn a_read_error_fails_the_policy() {
    let result = CloudPcRedirectionPolicy::from_values(|name| {
        if name == "AllowCameraRedirection" {
            Err(io::Error::other("unsupported type"))
        } else {
            Ok(None)
        }
    });

    assert!(result.is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch redirection policy (a value of 0 turns its redirection off whatever the connection file asks)
#[test]
fn a_switch_launch_drops_forbidden_redirections() {
    let config = redirecting_builder()
        .with_virtual_desktop_switch(Some("ms-cloudpc:switch".to_owned()))
        .with_cloud_pc_launch_mode(Some(CloudPcLaunchMode::FastSwitch))
        .with_cloud_pc_policy(forbid_all())
        .build()
        .expect("valid configuration");
    let channels = config.channels();

    assert_eq!(channels.clipboard, ClipboardType::Disable);
    assert!(!channels.rdpdr.printers);
    assert!(!channels.easy_print);
    assert!(channels.rdpdr.drives.is_empty());
    assert!(!channels.rdpdr.ports);
    assert!(!channels.audio_capture);
    assert!(!channels.location);
    assert_eq!(channels.cameras, CameraConfig::default());
    assert_eq!(channels.usb, None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch launch modes (msrdc applies the policy only when its fast switch predicate holds)
#[rstest::rstest]
#[case::ordinary(None, None)]
#[case::channel_only(None, Some("ms-cloudpc:switch"))]
#[case::boot_to_cloud(Some(CloudPcLaunchMode::BootToCloud), Some("ms-cloudpc:boot"))]
fn launches_other_than_switch_ignore_the_policy(
    #[case] mode: Option<CloudPcLaunchMode>,
    #[case] launch_uri: Option<&str>,
) {
    let config = redirecting_builder()
        .with_cloud_pc_launch_mode(mode)
        .with_virtual_desktop_switch(launch_uri.map(str::to_owned))
        .with_cloud_pc_policy(forbid_all())
        .build()
        .expect("valid configuration");
    let channels = config.channels();

    assert_eq!(channels.clipboard, ClipboardType::Enable);
    assert!(channels.rdpdr.printers);
    assert!(channels.easy_print);
    assert!(!channels.rdpdr.drives.is_empty());
    assert!(channels.rdpdr.ports);
    assert!(channels.audio_capture);
    assert!(channels.location);
    assert!(channels.cameras.redirect_all);
    assert!(channels.usb.is_some());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch redirection policy (a value other than 0 leaves the connection file's setting)
#[test]
fn an_allowing_policy_keeps_the_requested_redirections() {
    let config = redirecting_builder()
        .with_virtual_desktop_switch(Some("ms-cloudpc:switch".to_owned()))
        .with_cloud_pc_launch_mode(Some(CloudPcLaunchMode::FastSwitch))
        .with_cloud_pc_policy(CloudPcRedirectionPolicy::default())
        .build()
        .expect("valid configuration");
    let channels = config.channels();

    assert_eq!(channels.clipboard, ClipboardType::Enable);
    assert!(channels.rdpdr.printers);
    assert!(channels.easy_print);
    assert!(!channels.rdpdr.drives.is_empty());
    assert!(channels.audio_capture);
    assert!(channels.usb.is_some());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch launch modes (msrdc compares `LaunchPartnerMode` with `_wcsicmp`)
#[rstest::rstest]
#[case::boot("boottocloud", Some(CloudPcLaunchMode::BootToCloud))]
#[case::boot_mixed_case("BootToCloud", Some(CloudPcLaunchMode::BootToCloud))]
#[case::switch("fastswitch", Some(CloudPcLaunchMode::FastSwitch))]
#[case::switch_upper_case("FASTSWITCH", Some(CloudPcLaunchMode::FastSwitch))]
#[case::empty("", None)]
#[case::padded(" fastswitch", None)]
#[case::other("switch", None)]
fn partner_mode_selects_the_launch_mode(#[case] mode: &str, #[case] expected: Option<CloudPcLaunchMode>) {
    assert_eq!(CloudPcLaunchMode::from_partner_mode(mode), expected);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch launch modes (the partner mode strings)
#[test]
fn launch_modes_round_trip_through_their_partner_mode() {
    for mode in [CloudPcLaunchMode::BootToCloud, CloudPcLaunchMode::FastSwitch] {
        assert_eq!(CloudPcLaunchMode::from_partner_mode(mode.as_partner_mode()), Some(mode));
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch launch modes (`ApplyFastSwitchSettingsOverrides` runs for fast switch only)
#[test]
fn only_switch_applies_the_redirection_policy() {
    assert!(CloudPcLaunchMode::FastSwitch.applies_redirection_policy());
    assert!(!CloudPcLaunchMode::BootToCloud.applies_redirection_policy());
}
