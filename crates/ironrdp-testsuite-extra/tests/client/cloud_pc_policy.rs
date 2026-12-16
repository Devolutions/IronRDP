use std::io;

use ironrdp_client::camera::CameraConfig;
use ironrdp_client::cloud_pc_policy::{CloudPcLaunchMode, CloudPcRedirectionPolicy};
use ironrdp_client::config::{ClipboardType, Config, ConfigBuilder, Destination, DriveRedirection};
use ironrdp_client::usb::UsbRedirectionConfig;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_rdpdr::{
    NoopRdpdrBackend, Rdpdr, RdpdrBackendFactory, RdpdrBackendFactoryResult, RdpdrBackendProduct, RdpdrDrive,
};

type Row = (&'static str, fn(&CloudPcRedirectionPolicy) -> bool);

fn forbid_all() -> CloudPcRedirectionPolicy {
    CloudPcRedirectionPolicy::from_values(&mut |_| Ok(Some(0))).expect("no lookup error")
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
        .with_smartcard(true)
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
    let policy = CloudPcRedirectionPolicy::from_values(&mut |_| Ok(None)).expect("no lookup error");

    // `each_zero_value_forbids_only_its_redirection` pins the default to allowing every redirection.
    assert_eq!(policy, CloudPcRedirectionPolicy::default());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch redirection policy (only a value of 0 forbids its row)
#[test]
fn each_zero_value_forbids_only_its_redirection() {
    let allowed = CloudPcRedirectionPolicy::from_values(&mut |_| Ok(Some(1))).expect("no lookup error");
    let forbidden = |name: &str| {
        CloudPcRedirectionPolicy::from_values(&mut |n| Ok(Some(if n == name { 0 } else { 2 })))
            .expect("no lookup error")
    };

    assert_eq!(allowed, CloudPcRedirectionPolicy::default());
    let rows: [Row; 9] = [
        ("AllowClipboardRedirection", |p| p.clipboard),
        ("AllowPrinterRedirection", |p| p.printers),
        ("AllowLocalHardDriveRedirection", |p| p.drives),
        ("AllowMicrophoneRedirection", |p| p.microphone),
        ("AllowLocationRedirection", |p| p.location),
        ("AllowCameraRedirection", |p| p.camera),
        ("AllowSmartCardRedirection", |p| p.smart_card),
        ("AllowUSBPortsRedirection", |p| p.usb),
        ("AllowCOMPortsRedirection", |p| p.com_ports),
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
    let result = CloudPcRedirectionPolicy::from_values(&mut |name| {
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
    assert!(channels.rdpdr.drives.is_empty());
    assert!(!channels.rdpdr.ports);
    assert!(!channels.audio_capture);
    assert!(!channels.location);
    assert_eq!(channels.cameras, CameraConfig::default());
    assert_eq!(channels.usb, None);
}

// oracle: mutant Easy Print left on when the policy forbids printers, though it redirects them over a channel of its own
#[test]
fn a_switch_printer_denial_also_turns_off_easy_print() {
    let policy = CloudPcRedirectionPolicy {
        printers: false,
        ..CloudPcRedirectionPolicy::default()
    };
    let config = redirecting_builder()
        .with_cloud_pc_launch_mode(Some(CloudPcLaunchMode::FastSwitch))
        .with_cloud_pc_policy(policy)
        .build()
        .expect("valid configuration");

    assert!(!config.channels().easy_print);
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

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch launch modes (`ApplyFastSwitchSettingsOverrides` runs for fast switch only)
#[test]
fn only_switch_applies_the_redirection_policy() {
    assert!(CloudPcLaunchMode::FastSwitch.applies_redirection_policy());
    assert!(!CloudPcLaunchMode::BootToCloud.applies_redirection_policy());
}

/// Whether a built configuration keeps each redirection Windows App applies the policy to, labelled with the policy
/// value that governs it.
fn kept(config: &Config) -> [(&'static str, bool); 9] {
    let channels = config.channels();
    [
        (
            "AllowClipboardRedirection",
            channels.clipboard != ClipboardType::Disable,
        ),
        ("AllowPrinterRedirection", channels.rdpdr.printers),
        ("AllowLocalHardDriveRedirection", !channels.rdpdr.drives.is_empty()),
        ("AllowMicrophoneRedirection", channels.audio_capture),
        ("AllowLocationRedirection", channels.location),
        ("AllowCameraRedirection", channels.cameras.redirect_all),
        ("AllowSmartCardRedirection", channels.rdpdr.smartcard),
        ("AllowUSBPortsRedirection", channels.usb.is_some()),
        ("AllowCOMPortsRedirection", channels.rdpdr.ports),
    ]
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch redirection policy (a value of 0 turns its row's redirection off whatever the connection file asks; other rows stay as the file sets them)
#[rstest::rstest]
#[case::clipboard("AllowClipboardRedirection")]
#[case::printers("AllowPrinterRedirection")]
#[case::drives("AllowLocalHardDriveRedirection")]
#[case::microphone("AllowMicrophoneRedirection")]
#[case::location("AllowLocationRedirection")]
#[case::camera("AllowCameraRedirection")]
#[case::smart_card("AllowSmartCardRedirection")]
#[case::usb("AllowUSBPortsRedirection")]
#[case::com_ports("AllowCOMPortsRedirection")]
fn a_switch_launch_drops_only_the_forbidden_redirection(#[case] forbidden: &str) {
    let policy = CloudPcRedirectionPolicy::from_values(&mut |name| Ok((name == forbidden).then_some(0)))
        .expect("no lookup error");
    let config = redirecting_builder()
        .with_virtual_desktop_switch(Some("ms-cloudpc:switch".to_owned()))
        .with_cloud_pc_launch_mode(Some(CloudPcLaunchMode::FastSwitch))
        .with_cloud_pc_policy(policy)
        .build()
        .expect("valid configuration");

    for (value, kept) in kept(&config) {
        assert_eq!(kept, value != forbidden, "{value} with {forbidden} = 0");
    }
}

/// An RDPDR backend factory that supplies a drive and drives connected later, as an embedder's may.
struct DriveFactory;

impl RdpdrBackendFactory for DriveFactory {
    fn build_rdpdr_backend(&self) -> RdpdrBackendFactoryResult<RdpdrBackendProduct> {
        Ok(RdpdrBackendProduct::new(
            Box::new(NoopRdpdrBackend),
            vec![RdpdrDrive::new(42, "fixtures".to_owned())],
        )
        .with_drive_hotplug(true))
    }
}

/// Builds the connector of a launch whose only RDPDR devices come from [`DriveFactory`], and reports whether its
/// RDPDR channel redirects drives: only the factory's drives give it the drive capability, which also takes the drives
/// the factory connects later.
fn redirects_factory_drives(mode: CloudPcLaunchMode, policy: CloudPcRedirectionPolicy) -> bool {
    let config = ConfigBuilder::new()
        .with_destination(Destination::new("cloudpc.example:3389").unwrap())
        .with_username("user")
        .with_password("password")
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_rdpdr(true)
        .with_printers(false)
        .with_ports(false)
        .with_virtual_desktop_switch(Some("ms-cloudpc:switch".to_owned()))
        .with_cloud_pc_launch_mode(Some(mode))
        .with_cloud_pc_policy(policy)
        .build()
        .expect("valid configuration");
    let mut connector =
        ironrdp_client::__test_build_connector_with_rdpdr(&config, Box::new(DriveFactory)).expect("build connector");
    connector
        .get_static_channel_processor::<Rdpdr>()
        .is_some_and(Rdpdr::drive_hotplug_available)
}

fn drives_forbidden() -> CloudPcRedirectionPolicy {
    CloudPcRedirectionPolicy {
        drives: false,
        ..CloudPcRedirectionPolicy::default()
    }
}

// oracle: mutant the drive denial skipped for the drives an RDPDR backend factory supplies, which no connection file lists
#[test]
fn a_switch_drive_denial_drops_the_drives_of_a_backend_factory() {
    assert!(!redirects_factory_drives(
        CloudPcLaunchMode::FastSwitch,
        drives_forbidden()
    ));
}

// oracle: mutant the drives of an RDPDR backend factory dropped whenever a Switch launch applies a policy
#[test]
fn a_switch_launch_that_allows_drives_keeps_the_drives_of_a_backend_factory() {
    assert!(redirects_factory_drives(
        CloudPcLaunchMode::FastSwitch,
        CloudPcRedirectionPolicy::default()
    ));
}

// oracle: mutant the drive denial applied to the drives an RDPDR backend factory supplies to a Boot launch
#[test]
fn a_boot_launch_keeps_the_drives_of_a_backend_factory() {
    assert!(redirects_factory_drives(
        CloudPcLaunchMode::BootToCloud,
        drives_forbidden()
    ));
}

// oracle: mutant a supplied policy reported as applied on a launch that applied none
#[rstest::rstest]
#[case::ordinary(None)]
#[case::boot(Some(CloudPcLaunchMode::BootToCloud))]
fn a_launch_outside_switch_mode_applies_no_policy(#[case] mode: Option<CloudPcLaunchMode>) {
    let config = redirecting_builder()
        .with_virtual_desktop_switch(Some("ms-cloudpc:boot".to_owned()))
        .with_cloud_pc_launch_mode(mode)
        .with_cloud_pc_policy(drives_forbidden())
        .build()
        .expect("valid configuration");

    assert_eq!(config.applied_cloud_pc_policy(), None);
    assert!(kept(&config).iter().all(|&(_, kept)| kept));
}

// oracle: mutant the supplied policy replaced by the applied one, or the applied one not recorded
#[test]
fn building_keeps_the_supplied_policy_and_reports_the_applied_one() {
    let config = redirecting_builder()
        .with_cloud_pc_launch_mode(Some(CloudPcLaunchMode::FastSwitch))
        .with_cloud_pc_policy(drives_forbidden())
        .build()
        .expect("valid configuration");

    assert_eq!(config.channels().cloud_pc_policy, Some(drives_forbidden()));
    assert_eq!(config.applied_cloud_pc_policy(), Some(drives_forbidden()));
}

// oracle: mutant the policy skipped for a Switch launch without a launch URI
#[test]
fn a_switch_launch_without_a_launch_uri_still_applies_the_policy() {
    let config = redirecting_builder()
        .with_cloud_pc_launch_mode(Some(CloudPcLaunchMode::FastSwitch))
        .with_cloud_pc_policy(drives_forbidden())
        .build()
        .expect("valid configuration");

    for (value, kept) in kept(&config) {
        assert_eq!(kept, value != "AllowLocalHardDriveRedirection", "{value}");
    }
}

// oracle: mutant a Switch launch without a supplied policy restricted where no registry holds one
#[cfg(not(windows))]
#[test]
fn a_switch_launch_without_a_policy_keeps_every_redirection_off_windows() {
    let config = redirecting_builder()
        .with_virtual_desktop_switch(Some("ms-cloudpc:switch".to_owned()))
        .with_cloud_pc_launch_mode(Some(CloudPcLaunchMode::FastSwitch))
        .build()
        .expect("valid configuration");

    assert_eq!(config.applied_cloud_pc_policy(), None);
    assert!(kept(&config).iter().all(|&(_, kept)| kept));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-w365/PROTOCOL.md §Boot and Switch redirection policy (a missing value or key, ERROR_FILE_NOT_FOUND, leaves the redirection on; any other error fails the launch)
#[cfg(windows)]
#[rstest::rstest]
#[case::read(0 /* ERROR_SUCCESS */, Some(Some(7)))]
#[case::missing(2 /* ERROR_FILE_NOT_FOUND */, Some(None))]
#[case::access_denied(5 /* ERROR_ACCESS_DENIED */, None)]
#[case::other_type(1630 /* ERROR_UNSUPPORTED_TYPE */, None)]
fn a_registry_read_allows_only_a_missing_value(#[case] status: u32, #[case] expected: Option<Option<u32>>) {
    let result = ironrdp_client::cloud_pc_policy::__test_dword_from_status(status, 7);

    assert_eq!(result.ok(), expected);
}
