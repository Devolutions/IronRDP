use std::fs;
use std::path::PathBuf;

use std::sync::Arc;

use ironrdp::connector::credssp::{KdcResolution, KerberosConfig};
use ironrdp_cfg::GatewayCredentialsSource;
use ironrdp_cfg::PropertySetExt as _;
#[cfg(windows)]
use ironrdp_client::config::MissingField;
use ironrdp_client::config::{
    AudioQualityMode, ClipboardType, ConfigBuilder, Destination, DriveRedirection, Transport, TransportKind,
    UdpVersion, VmConnectMode,
};
use ironrdp_client::h264::H264DecoderFactory;
use ironrdp_pdu::gcc::{ClientMonitorData, Monitor, MonitorFlags};
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, MinorPlatformType, RailSupportLevel};
use ironrdp_viewer::cli::{PrinterOptions, PrinterSelection, ViewerConfig, parse_config_from};
use uuid::Uuid;

struct TempRdpFile {
    path: PathBuf,
}

impl TempRdpFile {
    fn new(content: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ironrdp-client-rdp-{}.rdp", Uuid::new_v4()));
        fs::write(&path, content).expect("failed to write temporary .rdp file");
        TempRdpFile { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempRdpFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn viewer_args(rdp_file: &TempRdpFile, extra_args: &[&str]) -> Vec<String> {
    let mut args = vec![
        "ironrdp-client".to_owned(),
        "--rdp-file".to_owned(),
        rdp_file.path().display().to_string(),
    ];

    args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    args
}

fn parse_config_from_rdp_result(content: &str, extra_args: &[&str]) -> anyhow::Result<ironrdp_client::config::Config> {
    let rdp_file = TempRdpFile::new(content);
    parse_config_from(viewer_args(&rdp_file, extra_args))
}

fn parse_viewer_config_from_rdp(content: &str, extra_args: &[&str]) -> ViewerConfig {
    let rdp_file = TempRdpFile::new(content);
    ViewerConfig::parse_from(viewer_args(&rdp_file, extra_args)).expect("failed to parse viewer config")
}

fn parse_config_from_rdp(content: &str, extra_args: &[&str]) -> ironrdp_client::config::Config {
    parse_config_from_rdp_result(content, extra_args).expect("failed to parse client config")
}

#[test]
fn gateway_is_disabled_when_gateway_usage_method_is_zero() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\ngatewayhostname:s:gw.example.com:443\ngatewayusagemethod:i:0\n",
        &[],
    );

    assert!(!matches!(config.transport(), Transport::Gateway(_)));
}

#[test]
fn gateway_is_disabled_when_gateway_usage_method_is_four() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\ngatewayhostname:s:gw.example.com:443\ngatewayusagemethod:i:4\n",
        &[],
    );

    assert!(!matches!(config.transport(), Transport::Gateway(_)));
}

#[test]
fn gateway_is_enabled_with_usage_method_one_and_file_credentials() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\ngatewayhostname:s:gw.example.com:443\ngatewayusagemethod:i:1\ngatewayusername:s:gw-user\nGatewayPassword:s:gw-pass\n",
        &[],
    );

    let Transport::Gateway(gw) = config.transport() else {
        panic!("gateway should be configured");
    };
    assert_eq!(gw.endpoint, "gw.example.com:443");
    assert_eq!(gw.username, "gw-user");
    assert_eq!(gw.password, "gw-pass");
    assert!(!gw.prefer_direct);
}

#[test]
fn gateway_detect_prefers_direct_when_hostname_is_set() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\ngatewayhostname:s:gw.example.com:443\ngatewayusagemethod:i:2\ngatewayusername:s:gw-user\nGatewayPassword:s:gw-pass\n",
        &[],
    );

    let Transport::Gateway(gw) = config.transport() else {
        panic!("gateway should be configured");
    };
    assert_eq!(gw.endpoint, "gw.example.com:443");
    assert!(gw.prefer_direct);
}

#[test]
fn no_credssp_cli_flag_overrides_rdp_enable_credssp_property() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\nenablecredsspsupport:i:1\n",
        &["--no-credssp"],
    );

    assert!(!config.connector().enable_credssp);
}

#[test]
fn gateway_channel_binding_is_on_unless_the_cli_flag_turns_it_off() {
    // oracle: mutant dropping the flag, or turning the binding off without it.
    let rdp = "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n";

    assert!(parse_config_from_rdp(rdp, &[]).gateway_channel_binding());
    assert!(!parse_config_from_rdp(rdp, &["--no-gw-channel-binding"]).gateway_channel_binding());
}

#[test]
fn windows_sspi_cli_flag_fails_in_a_build_without_it() {
    // oracle: mutant silently falling back to sspi when the requested Windows backend is unavailable.
    let error = parse_config_from_rdp_result(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n",
        &["--sspi", "windows"],
    )
    .expect_err("the Windows SSPI is not in this build");

    assert!(format!("{error:#}").contains("native-sspi"));
}

#[test]
fn bare_destination_keeps_the_ordinary_rdp_default() {
    let bare = Destination::new("rdp.example.com").expect("valid bare destination");
    let explicit = Destination::new("rdp.example.com:3389").expect("valid explicit destination");

    assert_eq!(bare.port(), 3389);
    assert_eq!(bare, explicit);
}

#[test]
fn vmconnect_uses_enhanced_mode_by_default() {
    let config = parse_config_from_rdp(
        "full address:s:hyperv.example.com:2179\nusername:s:test-user\nClearTextPassword:s:test-pass\n",
        &["--vmconnect", "efd1efab-c750-4262-b1bb-af0f7733bdd6"],
    );

    assert_eq!(config.vmconnect_mode(), Some(VmConnectMode::Enhanced));
}

#[test]
fn vmconnect_bare_destination_defaults_to_port_2179() {
    let config = parse_config_from([
        "ironrdp-viewer",
        "-u",
        "test-user",
        "-p",
        "test-pass",
        "--vmconnect",
        "efd1efab-c750-4262-b1bb-af0f7733bdd6",
        "hyperv.example.com",
    ])
    .expect("valid vmconnect configuration");

    assert_eq!(config.destination().port(), 2179);
}

#[test]
fn vmconnect_preserves_explicit_destination_port() {
    for port in [3389, 12_345] {
        let destination = format!("hyperv.example.com:{port}");
        let config = parse_config_from([
            "ironrdp-viewer",
            "-u",
            "test-user",
            "-p",
            "test-pass",
            "--vmconnect",
            "efd1efab-c750-4262-b1bb-af0f7733bdd6",
            &destination,
        ])
        .expect("valid vmconnect configuration");

        assert_eq!(config.destination().port(), port);
    }
}

#[test]
fn vmconnect_basic_flag_selects_basic_mode() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    let config = parse_config_from_rdp(
        "full address:s:hyperv.example.com:2179\nusername:s:test-user\nClearTextPassword:s:test-pass\n",
        &["--vmconnect", VM_ID, "--vmconnect-basic"],
    );

    assert_eq!(config.vmconnect_mode(), Some(VmConnectMode::Basic));
    assert_eq!(config.properties().vmconnect_id(), Some(VM_ID));
    assert_eq!(config.properties().vmconnect_basic(), Some(true));
}

#[cfg(windows)]
#[test]
fn vmconnect_current_user_cli_flag_needs_no_credentials() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    let config = parse_config_from([
        "ironrdp-viewer",
        "localhost",
        "--vmconnect",
        VM_ID,
        "--vmconnect-current-user",
    ])
    .expect("valid current-user VMConnect configuration");

    assert!(config.vmconnect_current_user());
    assert_eq!(config.vm_id(), Some(VM_ID));
    assert_eq!(config.properties().vmconnect_current_user(), Some(true));
}

#[test]
fn vmconnect_properties_restore_typed_config() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    let config = parse_config_from_rdp(
        &format!(
            "full address:s:hyperv.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\nironrdp_vmconnect:s:{VM_ID}\nironrdp_vmconnect_basic:i:1\n"
        ),
        &[],
    );

    assert_eq!(config.vm_id(), Some(VM_ID));
    assert_eq!(config.vmconnect_mode(), Some(VmConnectMode::Basic));
    assert_eq!(config.destination().port(), 2179);
}

#[cfg(windows)]
#[test]
fn vmconnect_current_user_needs_no_password_and_preserves_explicit_product_id() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    const INSTANCE_ID: &str = "0123456789abcdef0123456789abcde";
    let config = parse_config_from_rdp(
        &format!(
            "full address:s:localhost\nironrdp_vmconnect:s:{VM_ID}\nironrdp_vmconnect_basic:i:1\nironrdp_vmconnect_current_user:i:1\n"
        ),
        &["--dig-product-id", INSTANCE_ID],
    );

    assert!(config.vmconnect_current_user());
    assert_eq!(config.vmconnect_mode(), Some(VmConnectMode::Basic));
    assert!(config.vmconnect_framebuffer_redirection());
    assert_eq!(config.connector().dig_product_id, INSTANCE_ID);
}

#[cfg(windows)]
#[test]
fn vmconnect_framebuffer_redirection_is_disabled_after_redirect_to_remote_host() {
    // oracle: regression #2615
    let mut config = parse_config_from_rdp(
        "full address:s:localhost\nironrdp_vmconnect:s:efd1efab-c750-4262-b1bb-af0f7733bdd6\nironrdp_vmconnect_current_user:i:1\n",
        &["--dig-product-id", "0123456789abcdef0123456789abcde"],
    );
    assert!(config.vmconnect_framebuffer_redirection());
    let redirection = ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu {
        session_id: 1,
        target_net_address: Some("192.0.2.1".into()),
        ..Default::default()
    };

    ironrdp_client::__test_apply_server_redirection(&mut config, &redirection).expect("apply server redirection");

    assert_eq!(config.destination().name(), "192.0.2.1");
    assert!(!config.vmconnect_framebuffer_redirection());
}

#[cfg(windows)]
#[test]
fn vmconnect_framebuffer_redirection_can_be_disabled() {
    // oracle: reference mstscax EnableFrameBufferRedirection=false disables the shared-framebuffer channel.
    let config = ConfigBuilder::new()
        .with_destination(Destination::new("localhost").unwrap())
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_vmconnect("efd1efab-c750-4262-b1bb-af0f7733bdd6")
        .with_vmconnect_current_user(true)
        .with_vmconnect_framebuffer_redirection(false)
        .build()
        .unwrap();
    assert!(!config.vmconnect_framebuffer_redirection());
    assert!(config.connector().dig_product_id.is_empty());
}

#[cfg(windows)]
#[test]
fn vmconnect_framebuffer_redirection_rejects_remote_hosts() {
    // oracle: reference Hyper-V shared framebuffers require a same-machine connection.
    let error = ConfigBuilder::new()
        .with_destination(Destination::new("hyperv.example.com").unwrap())
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_vmconnect("efd1efab-c750-4262-b1bb-af0f7733bdd6")
        .with_vmconnect_current_user(true)
        .with_vmconnect_framebuffer_redirection(true)
        .build()
        .unwrap_err();
    assert!(error.to_string().contains("requires a direct loopback connection"));
}

#[cfg(windows)]
#[test]
fn current_user_vmconnect_rejects_an_explicit_kdc_proxy() {
    // oracle: mutant accepting a KDC proxy that native current-user VMConnect never consumes.
    let error = ConfigBuilder::new()
        .with_destination(Destination::new("127.0.0.1").unwrap())
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_vmconnect("efd1efab-c750-4262-b1bb-af0f7733bdd6")
        .with_vmconnect_current_user(true)
        .with_vmconnect_framebuffer_redirection(false)
        .with_kerberos_config(KerberosConfig {
            kdc_resolution: KdcResolution::KdcUrl(Some("https://proxy.example.com/KdcProxy".parse().unwrap())),
            hostname: "client".to_owned(),
        })
        .build()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not support explicit Kerberos or KDC proxy")
    );
}

#[cfg(windows)]
#[test]
fn vmconnect_current_user_rejects_rdcleanpath() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    let error = parse_config_from_rdp_result(
        &format!("full address:s:localhost\nironrdp_vmconnect:s:{VM_ID}\nironrdp_vmconnect_current_user:i:1\n"),
        &[
            "--rdcleanpath-url",
            "wss://rdcleanpath.example.com",
            "--rdcleanpath-token",
            "test-token",
        ],
    )
    .expect_err("current-user VMConnect must reject RDCleanPath");

    assert!(
        error
            .to_string()
            .contains("vmconnect current-user authentication is not supported with RDCleanPath"),
        "unexpected error: {error:#}"
    );
}

#[test]
fn gateway_smart_card_replaces_gateway_password() {
    use ironrdp_cfg::GatewayCredentialsSource;
    use ironrdp_client::config::{MissingField, TransportKind};

    // oracle: explicit smart-card credentials make the SmartCard source valid.
    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.set_gateway_credentials_source(GatewayCredentialsSource::SmartCard);
    let smart_card = ironrdp_mstsgu::GwSmartCardCredentials {
        username: "user@example.test".to_owned(),
        pin: "1234".to_owned(),
        certificate: vec![0x30, 0x00],
        private_key: None,
        reader_name: String::new(),
        card_name: None,
        container_name: Some("container".to_owned()),
        csp_name: Some("Microsoft Base Smart Card Crypto Provider".to_owned()),
    };
    let builder = |transport: TransportKind| {
        ConfigBuilder::new()
            .with_destination(Destination::new("server.example.test").expect("valid destination"))
            .with_username("server-user")
            .with_password("server-password")
            .with_client_build(1)
            .with_client_dir("C:\\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("client")
            .with_transport(transport)
            .with_property_set(&properties)
            .expect("valid smart-card gateway source")
            .with_gateway_smart_card(smart_card.clone())
    };

    let http = builder(TransportKind::Gateway {
        endpoint: "gateway.example.test:443".to_owned(),
        prefer_direct: false,
    });
    assert!(!http.missing().contains(&MissingField::GatewayPassword));
    let config = http.build().expect("smart-card gateway config");
    let Transport::Gateway(gateway) = config.transport() else {
        panic!("expected HTTP gateway transport");
    };
    let configured = gateway.smart_card.as_deref().expect("smart card reaches the gateway");
    assert_eq!(configured.username, "user@example.test");
    assert_eq!(configured.container_name.as_deref(), Some("container"));

    let error = builder(TransportKind::GatewayRpch {
        endpoint: "gateway.example.test:443".to_owned(),
        prefer_direct: false,
    })
    .with_gateway_username("gateway-user")
    .with_gateway_password("gateway-password")
    .build()
    .expect_err("RPC-over-HTTP cannot carry smart-card credentials");
    assert!(error.to_string().contains("smart-card"), "unexpected error: {error:#}");
}

#[cfg(windows)]
#[test]
fn current_user_vmconnect_requires_gateway_source_credentials() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    let builder = |gateway_username: Option<&str>, gateway_password: Option<&str>| {
        let mut properties = ironrdp_propertyset::PropertySet::new();
        properties.set_gateway_credentials_source(GatewayCredentialsSource::UseServerCredentials);
        let mut builder = ConfigBuilder::new()
            .with_destination(Destination::new("localhost").expect("valid destination"))
            .with_client_build(1)
            .with_client_dir("C:\\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("client")
            .with_vmconnect(VM_ID)
            .with_vmconnect_current_user(true)
            .with_transport(TransportKind::Gateway {
                endpoint: "gateway.example.com:443".to_owned(),
                prefer_direct: false,
            })
            .with_property_set(&properties)
            .expect("valid gateway credential source");
        if let Some(username) = gateway_username {
            builder = builder.with_gateway_username(username);
        }
        if let Some(password) = gateway_password {
            builder = builder.with_gateway_password(password);
        }
        builder
    };

    let missing = builder(None, None);
    assert_eq!(missing.missing(), [MissingField::Username, MissingField::Password]);
    assert_eq!(
        missing
            .build()
            .expect_err("gateway source credentials must be required")
            .to_string(),
        "missing required configuration: username, password"
    );
    assert_eq!(builder(Some("gateway-user"), None).missing(), [MissingField::Password]);
    assert_eq!(
        builder(None, Some("gateway-password")).missing(),
        [MissingField::Username]
    );
}

#[cfg(windows)]
#[test]
fn loopback_vmconnect_hosts_offer_framebuffer_redirection() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    const INSTANCE_ID: &str = "0123456789abcdef0123456789abcde";
    for host in ["localhost", "localhost.", ".", "127.0.0.1", "[::1]"] {
        let config = parse_config_from_rdp(
            &format!("full address:s:{host}\nironrdp_vmconnect:s:{VM_ID}\nironrdp_vmconnect_current_user:i:1\n"),
            &["--dig-product-id", INSTANCE_ID],
        );

        assert!(
            config.vmconnect_framebuffer_redirection(),
            "{host} should be eligible for frame-buffer redirection"
        );
        if host == "." {
            assert_eq!(config.destination().name(), "localhost");
            assert_eq!(
                config
                    .properties()
                    .full_address()
                    .expect("valid full address")
                    .expect("normalized full address")
                    .to_string(),
                "localhost"
            );
        }
    }
}

#[cfg(windows)]
#[test]
fn gateway_fallback_vmconnect_does_not_offer_local_framebuffer_redirection() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    let config = parse_config_from_rdp(
        &format!(
            "full address:s:localhost\nironrdp_vmconnect:s:{VM_ID}\nironrdp_vmconnect_current_user:i:1\ngatewayhostname:s:gateway.example.com\ngatewayusagemethod:i:2\ngatewayusername:s:gateway-user\nGatewayPassword:s:gateway-password\n"
        ),
        &[],
    );

    let Transport::Gateway(gateway) = config.transport() else {
        panic!("gateway fallback transport expected");
    };
    assert!(gateway.prefer_direct);
    assert!(!config.vmconnect_framebuffer_redirection());
    assert!(config.connector().dig_product_id.is_empty());
}

#[cfg(windows)]
#[test]
fn rdcleanpath_vmconnect_does_not_offer_local_framebuffer_redirection() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    let config = parse_config_from_rdp(
        &format!(
            "full address:s:localhost\nusername:s:test-user\nClearTextPassword:s:test-pass\nironrdp_vmconnect:s:{VM_ID}\n"
        ),
        &[
            "--rdcleanpath-url",
            "wss://rdcleanpath.example.com",
            "--rdcleanpath-token",
            "test-token",
        ],
    );

    assert!(matches!(config.transport(), Transport::RDCleanPath(_)));
    assert!(!config.vmconnect_framebuffer_redirection());
    assert!(config.connector().dig_product_id.is_empty());
}

#[cfg(windows)]
#[test]
fn remote_vmconnect_does_not_offer_local_framebuffer_redirection() {
    const VM_ID: &str = "efd1efab-c750-4262-b1bb-af0f7733bdd6";
    let config = parse_config_from_rdp(
        &format!(
            "full address:s:hyperv.example.com\nironrdp_vmconnect:s:{VM_ID}\nironrdp_vmconnect_current_user:i:1\n"
        ),
        &[],
    );

    assert!(config.vmconnect_current_user());
    assert!(!config.vmconnect_framebuffer_redirection());
    assert!(config.connector().dig_product_id.is_empty());
}

#[test]
fn vmconnect_accepts_rds_gateway() {
    // The gateway channel-create now forwards the destination port, so
    // VMConnect (port 2179) can be tunneled through an RD Gateway.
    let config = parse_config_from_rdp(
        "full address:s:hyperv.example.com:2179\nusername:s:test-user\nClearTextPassword:s:test-pass\n",
        &[
            "--vmconnect",
            "efd1efab-c750-4262-b1bb-af0f7733bdd6",
            "--gw-endpoint",
            "gw.example.com:443",
            "--gw-user",
            "gw-user",
            "--gw-pass",
            "gw-pass",
        ],
    );

    assert!(matches!(config.transport(), Transport::Gateway(_)));
    assert_eq!(config.destination().port(), 2179);
}

#[test]
fn vmconnect_rejects_disabled_security() {
    for disabled_security in ["--no-tls", "--no-credssp"] {
        let err = parse_config_from_rdp_result(
            "full address:s:hyperv.example.com:2179\nusername:s:test-user\nClearTextPassword:s:test-pass\n",
            &["--vmconnect", "efd1efab-c750-4262-b1bb-af0f7733bdd6", disabled_security],
        )
        .expect_err("vmconnect security requirements must fail during configuration");

        assert!(
            err.to_string().contains("requires"),
            "unexpected error for {disabled_security}: {err:#}"
        );
    }
}

#[test]
fn kdc_proxy_name_is_normalized_to_https_url() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\nkdcproxyname:s:kdc.example.com\n",
        &[],
    );

    let kerberos = config.kerberos_config().expect("kerberos config should be present");
    let kdc_proxy_url = match &kerberos.kdc_resolution {
        KdcResolution::KdcUrl(Some(url)) => url,
        _ => panic!("kdc proxy url should be present"),
    };
    assert_eq!(kdc_proxy_url.as_str(), "https://kdc.example.com/KdcProxy");
}

#[test]
fn redirectclipboard_zero_disables_clipboard_for_default_mode() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\nredirectclipboard:i:0\n",
        &[],
    );

    assert!(matches!(config.channels().clipboard, ClipboardType::Disable));
}

#[test]
fn printer_redirection_follows_redirectprinters_like_the_daemon() {
    let rdp = "full address:s:rdp.example.com
username:s:test-user
ClearTextPassword:s:test-pass
";

    assert!(!parse_viewer_config_from_rdp(rdp, &[]).redirect_printers());

    // The daemon honors `redirectprinters:i:1`; the viewer does the same for the default printer.
    let stock = parse_viewer_config_from_rdp(
        &format!(
            "{rdp}redirectprinters:i:1
"
        ),
        &[],
    );
    assert_eq!(
        stock.printers().map(|printers| &printers.selection),
        Some(&PrinterSelection::Default)
    );
    let channels = stock.into_config().expect("failed to build client config");
    assert!(channels.channels().rdpdr.enabled);
    assert!(channels.channels().rdpdr.printers);

    // `ironrdp_rdpdr:i:0` takes precedence over the file property, as in the daemon.
    assert!(
        !parse_viewer_config_from_rdp(
            &format!(
                "{rdp}redirectprinters:i:1
ironrdp_rdpdr:i:0
"
            ),
            &[],
        )
        .redirect_printers()
    );

    // `redirectprinters:i:0` keeps printers off in the client configuration too.
    let disabled = parse_config_from_rdp(
        &format!(
            "{rdp}redirectprinters:i:0
"
        ),
        &[],
    );
    assert!(!disabled.channels().rdpdr.printers);

    let viewer = parse_viewer_config_from_rdp(
        &format!(
            "{rdp}ironrdp_rdpdr:i:0
redirectprinters:i:0
"
        ),
        &["--printer"],
    );
    assert!(viewer.redirect_printers());
    let config = viewer.into_config().expect("failed to build client config");
    assert!(config.channels().rdpdr.enabled);
    assert!(config.channels().rdpdr.printers);
}

#[test]
fn printer_queue_options_select_named_printers_and_drivers() {
    let rdp = "full address:s:rdp.example.com
username:s:test-user
ClearTextPassword:s:test-pass
";

    let viewer = parse_viewer_config_from_rdp(
        rdp,
        &[
            "--printer-queue",
            "Office,HP Universal Printing PCL 6",
            "--printer-queue",
            r"\\print\Lobby",
            "--printer-default",
            "Office",
        ],
    );
    assert_eq!(
        viewer.printers(),
        Some(&PrinterOptions {
            selection: PrinterSelection::Named(vec!["Office".to_owned(), r"\\print\Lobby".to_owned()]),
            drivers: vec![("Office".to_owned(), "HP Universal Printing PCL 6".to_owned())],
            default_queue: Some("Office".to_owned()),
        })
    );

    let all = parse_viewer_config_from_rdp(rdp, &["--printer-all", "--printer-queue", "Office,Generic / Text Only"]);
    assert_eq!(
        all.printers()
            .map(|printers| (&printers.selection, printers.drivers.len())),
        Some((&PrinterSelection::All, 1))
    );

    // `--printer` keeps the default selection; entries only override drivers.
    let default = parse_viewer_config_from_rdp(rdp, &["--printer", "--printer-queue", "Office,Generic / Text Only"]);
    assert_eq!(
        default
            .printers()
            .map(|printers| (&printers.selection, printers.drivers.len())),
        Some((&PrinterSelection::Default, 1))
    );

    // RPC hosts take printer selection from connect properties, so printer flags are rejected.
    for flags in [
        &["--printer"][..],
        &["--printer-all"],
        &["--printer-queue", "Office"],
        &["--printer-default", "Office"],
    ] {
        let args = ["ironrdp-viewer", "--rpc"].into_iter().chain(flags.iter().copied());
        assert!(ViewerConfig::parse_from(args).is_err(), "{flags:?}");
    }

    let rdp_file = TempRdpFile::new(rdp);
    for invalid in [
        &["--printer-default", "Office"][..],
        &["--printer-queue", "Office,"],
        &["--printer-all", "--printer-queue", "Office"],
        &["--printer", "--printer-queue", "Office"],
        &["--printer", "--printer-all"],
    ] {
        assert!(
            ViewerConfig::parse_from(viewer_args(&rdp_file, invalid)).is_err(),
            "{invalid:?} must be rejected"
        );
    }
}

const DRIVE_TEST_RDP: &str = "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n";

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[test]
fn rpc_viewer_accepts_download_only_directory() {
    let directory = std::env::current_dir().expect("current directory exists");
    let input = directory.to_str().expect("current directory is UTF-8");

    // oracle: mutant RPC viewer cannot select the download-only client directory.
    let config = ViewerConfig::parse_from(["ironrdp-viewer", "--rpc", "--rdpdr-download-dir", input])
        .expect("parse RPC download directory");
    assert_eq!(config.rdpdr_download_dir(), Some(directory.as_path()));
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[test]
fn download_only_directory_requires_rpc_viewer() {
    let directory = std::env::current_dir().expect("current directory exists");
    let input = directory.to_str().expect("current directory is UTF-8");

    // oracle: mutant silently ignoring a download directory outside the supported RPC host.
    assert!(ViewerConfig::parse_from(["ironrdp-viewer", "--rdpdr-download-dir", input]).is_err());
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[test]
fn rpc_viewer_does_not_redirect_downloads_without_opt_in() {
    // oracle: mutant exposing a client directory without explicit selection.
    let config = ViewerConfig::parse_from(["ironrdp-viewer", "--rpc"]).expect("parse RPC viewer");
    assert_eq!(config.rdpdr_download_dir(), None);
}

#[test]
fn rdp_file_selects_drives_to_redirect() {
    let config = parse_config_from_rdp(
        &format!("{DRIVE_TEST_RDP}drivestoredirect:s:C:\\;e:\\;DynamicDrives\nredirectdrives:i:1\n"),
        &[],
    );

    let drives = config.channels().rdpdr.drives;
    assert!(!drives.redirects_all());
    assert!(drives.redirects_dynamic());
    assert_eq!(drives.letters().collect::<String>(), "CE");
}

#[test]
fn legacy_redirect_drives_selects_every_drive() {
    let config = parse_config_from_rdp(
        &format!("{DRIVE_TEST_RDP}drivestoredirect:s:\nredirectdrives:i:1\n"),
        &[],
    );
    assert_eq!(config.channels().rdpdr.drives, DriveRedirection::all());

    let config = parse_config_from_rdp(&format!("{DRIVE_TEST_RDP}drivestoredirect:s:\n"), &[]);
    assert!(config.channels().rdpdr.drives.is_empty());
}

#[test]
fn drive_cli_flags_override_the_rdp_file() {
    let rdp = format!("{DRIVE_TEST_RDP}drivestoredirect:s:C:\\\n");

    let config = parse_config_from_rdp(&rdp, &["--drives"]);
    assert_eq!(config.channels().rdpdr.drives, DriveRedirection::all());
    assert_eq!(config.properties().drives_to_redirect(), Some("*"));

    let config = parse_config_from_rdp(&rdp, &["--dynamic-drives"]);
    let drives = config.channels().rdpdr.drives;
    assert!(drives.redirects_dynamic());
    assert_eq!(drives.letters().collect::<String>(), "C");
    assert_eq!(config.properties().drives_to_redirect(), Some(r"C:\;DynamicDrives"));

    let config = parse_config_from_rdp(&format!("{DRIVE_TEST_RDP}ironrdp_rdpdr:i:0\n"), &["--dynamic-drives"]);
    assert!(config.channels().rdpdr.enabled);
}

#[test]
fn named_drive_cli_options_are_collected() {
    let viewer = parse_viewer_config_from_rdp(
        DRIVE_TEST_RDP,
        &[
            "--drive",
            r"Data,D:\data,2026",
            "--drive",
            r"tmp,C:\Temp",
            "--home-drive",
        ],
    );

    let drives = viewer.named_drives();
    assert_eq!(drives.len(), 3);
    assert_eq!(drives[0].name, "Data");
    assert_eq!(drives[0].path, PathBuf::from(r"D:\data,2026"));
    assert_eq!(drives[1].name, "tmp");
    assert_eq!(drives[2].name, "home");
    assert!(!drives[2].path.as_os_str().is_empty());
    assert!(viewer.into_config().expect("valid config").channels().rdpdr.enabled);

    for invalid in ["Data", r",C:\", "Data,"] {
        assert!(
            ViewerConfig::parse_from(["ironrdp-viewer", "--drive", invalid]).is_err(),
            "{invalid}"
        );
    }

    // RPC hosts take drive selection from connect properties, so drive flags are rejected.
    for flags in [
        &["--drives"][..],
        &["--dynamic-drives"],
        &["--home-drive"],
        &["--drive", r"Data,C:\"],
    ] {
        let args = ["ironrdp-viewer", "--rpc"].into_iter().chain(flags.iter().copied());
        assert!(ViewerConfig::parse_from(args).is_err(), "{flags:?}");
    }
}

#[cfg(windows)]
#[test]
fn named_drives_are_validated_before_connecting() {
    use ironrdp_client::rdp::RdpInputSender;
    use ironrdp_viewer::cli::NamedDrive;
    use ironrdp_viewer::drives::ViewerDrives;

    let (input_sender, _input_receiver) = RdpInputSender::channel(1);
    let windows_directory = PathBuf::from(std::env::var("SystemRoot").expect("SystemRoot is set on Windows"));
    let drive = |name: &str, path: &std::path::Path| NamedDrive {
        name: name.to_owned(),
        path: path.to_owned(),
    };
    let factory_with = |selection: DriveRedirection, drives: Vec<NamedDrive>| {
        ViewerDrives::new(selection, drives).backend_factory(&input_sender)
    };
    let factory = |drives: Vec<NamedDrive>| factory_with(DriveRedirection::default(), drives);

    let (valid, watcher) = factory(vec![drive("Data", &windows_directory)]).expect("valid named drive");
    assert_eq!(valid.initial_drives(), vec![(27, "Data".to_owned())]);
    assert!(watcher.is_none());

    let rejected = [
        // Names are case-insensitive.
        vec![
            drive("Data", &windows_directory),
            drive("data", &windows_directory.join("System32")),
        ],
        // A root may be redirected only once.
        vec![drive("One", &windows_directory), drive("Two", &windows_directory)],
        // Missing directories, files, and network shares cannot be drive roots.
        vec![drive("Missing", &windows_directory.join("ironrdp-missing-directory"))],
        vec![drive("File", &windows_directory.join("notepad.exe"))],
        vec![drive(
            "Share",
            std::path::Path::new(r"\\localhost\ironrdp-missing-share"),
        )],
    ];
    for drives in rejected {
        let names = drives.iter().map(|drive| drive.name.clone()).collect::<Vec<_>>();
        assert!(factory(drives).is_err(), "{names:?}");
    }

    // Drive-letter names belong to logical drives once drive letters are redirected.
    assert!(factory(vec![drive("C:", &windows_directory)]).is_ok());
    assert!(factory_with(DriveRedirection::parse("D"), vec![drive("C:", &windows_directory)]).is_err());
}

#[cfg(windows)]
#[test]
fn rdpdr_disabled_in_the_rdp_file_drops_drive_letters() {
    let config = parse_config_from_rdp(
        &format!("{DRIVE_TEST_RDP}ironrdp_rdpdr:i:0\ndrivestoredirect:s:*\n"),
        &[],
    );
    let rdpdr = &config.channels().rdpdr;
    assert!(!rdpdr.enabled);
    assert!(ironrdp_viewer::drives::ViewerDrives::from_rdpdr_config(rdpdr, Vec::new()).is_empty());
}

#[test]
fn port_redirection_follows_the_cli_and_redirectcomports() {
    use ironrdp_viewer::cli::{PortChoice, PortOptions};

    let rdp = "full address:s:rdp.example.com
username:s:test-user
ClearTextPassword:s:test-pass
";

    assert!(!parse_viewer_config_from_rdp(rdp, &[]).ports().is_enabled());
    assert!(
        !parse_viewer_config_from_rdp(
            &format!(
                "{rdp}redirectcomports:i:0
"
            ),
            &[]
        )
        .ports()
        .is_enabled()
    );

    let all = parse_viewer_config_from_rdp(
        &format!(
            "{rdp}redirectcomports:i:1
"
        ),
        &[],
    );
    assert_eq!(
        all.ports(),
        &PortOptions {
            serial: PortChoice::All,
            parallel: PortChoice::All,
        }
    );
    let config = all.into_config().expect("failed to build client config");
    assert!(config.channels().rdpdr.enabled);
    assert!(config.channels().rdpdr.ports);

    // The file's channel disable wins over its own port selection.
    let disabled = parse_viewer_config_from_rdp(
        &format!(
            "{rdp}redirectcomports:i:1
ironrdp_rdpdr:i:0
"
        ),
        &[],
    );
    assert!(!disabled.ports().is_enabled());
    assert!(
        !disabled
            .into_config()
            .expect("failed to build client config")
            .channels()
            .rdpdr
            .enabled
    );

    // Explicit CLI ports replace the file's all-ports selection.
    let named = parse_viewer_config_from_rdp(
        &format!(
            "{rdp}redirectcomports:i:0
"
        ),
        &["--serial", "COM3", "--serial", "com4", "--parallel", "all"],
    );
    assert_eq!(
        named.ports(),
        &PortOptions {
            serial: PortChoice::Named(vec!["COM3".to_owned(), "com4".to_owned()]),
            parallel: PortChoice::All,
        }
    );
    let config = named.into_config().expect("failed to build client config");
    assert!(config.channels().rdpdr.ports);
    assert_eq!(config.properties().redirect_com_ports(), Some(true));

    // RPC hosts take port selection from connect properties, so port flags are rejected.
    for flags in [&["--serial", "COM3"][..], &["--parallel", "all"]] {
        let args = ["ironrdp-viewer", "--rpc"].into_iter().chain(flags.iter().copied());
        assert!(ViewerConfig::parse_from(args).is_err(), "{flags:?}");
    }
}

// oracle: reference Supported RDP properties, audiomode (https://learn.microsoft.com/azure/virtual-desktop/rdp-properties: 0 plays sounds on the local device, 1 in the remote session, 2 not at all)
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1 (INFO_NOAUDIOPLAYBACK is clear only when audio plays on the client, which is what the legacy field set to true requests)
#[rstest::rstest]
#[case::client("0", ironrdp_connector::AudioPlaybackMode::Client, true)]
#[case::server("1", ironrdp_connector::AudioPlaybackMode::Server, false)]
#[case::disabled("2", ironrdp_connector::AudioPlaybackMode::Disabled, false)]
fn audiomode_selects_audio_playback_mode(
    #[case] audiomode: &str,
    #[case] expected_mode: ironrdp_connector::AudioPlaybackMode,
    #[case] expected_legacy_playback: bool,
) {
    let config = parse_config_from_rdp(
        &format!(
            "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\naudiomode:i:{audiomode}\n"
        ),
        &[],
    );

    assert_eq!(config.connector().audio_playback_mode(), expected_mode);
    #[expect(
        deprecated,
        reason = "consumers that still read the legacy field rely on the builder mirroring the mode"
    )]
    let legacy_playback = config.connector().enable_audio_playback;
    assert_eq!(legacy_playback, expected_legacy_playback);
}

// oracle: mutant an out-of-range audiomode rejected or read as disabled audio (no document decides; IronRDP keeps the default, which plays sounds on the local device)
#[test]
fn invalid_audiomode_falls_back_to_audio_playback_enabled() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\naudiomode:i:99\n",
        &[],
    );

    assert_eq!(
        config.connector().audio_playback_mode(),
        ironrdp_connector::AudioPlaybackMode::Client
    );
}

#[test]
fn certificate_validation_preserves_the_default_and_callbacks_are_explicit() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n",
        &[],
    );
    assert_eq!(
        config.certificate_validation(),
        ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate
    );

    let callback: ironrdp_tls::CertificateValidationCallback = Arc::new(|certificate, server_name, reason| {
        certificate == b"test certificate" && server_name == "rdp.example.com" && reason == "untrusted issuer"
    });
    let config = ConfigBuilder::new()
        .with_destination(Destination::from_parts("rdp.example.com", 3389))
        .with_username("test-user")
        .with_password("test-pass")
        .with_client_build(1)
        .with_client_dir("C:\\Windows\\System32")
        .with_client_name("ironrdp-tests")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_certificate_validation_callback(Arc::clone(&callback))
        .build()
        .expect("valid callback configuration");
    assert_eq!(
        config.certificate_validation(),
        ironrdp_tls::CertificateValidation::Strict
    );
    let callback = config
        .certificate_validation_callback()
        .expect("certificate validation callback must be retained");
    assert!(callback(b"test certificate", "rdp.example.com", "untrusted issuer"));
    assert!(!callback(b"other certificate", "rdp.example.com", "untrusted issuer"));
}

#[test]
fn desktop_dimensions_are_parsed_from_rdp_file() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\ndesktopwidth:i:1024\ndesktopheight:i:768\ndesktopscalefactor:i:125\n",
        &[],
    );

    assert_eq!(config.connector().desktop_size.width, 1024);
    assert_eq!(config.connector().desktop_size.height, 768);
    assert_eq!(config.connector().desktop_scale_factor, 125);
}

// oracle: mutant ConfigBuilder::build dropping a generic option on its way to the built Config.
#[test]
fn generic_builder_options_reach_connector_configuration() {
    use ironrdp::pdu::gcc::ConnectionType;
    use ironrdp::pdu::rdp::client_info::PerformanceFlags;

    let performance_flags = PerformanceFlags::DISABLE_WALLPAPER | PerformanceFlags::DISABLE_THEMING;
    let config = ConfigBuilder::new()
        .with_destination(Destination::from_parts("rdp.example.com", 3389))
        .with_username("test-user")
        .with_password("test-pass")
        .with_client_build(1)
        .with_client_dir("C:\\Windows\\System32")
        .with_client_name("ironrdp-tests")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_minor_platform(MinorPlatformType::WINDOWS_NT)
        .with_keyboard_layout(0x0000_0409)
        .with_connection_type(ConnectionType::BroadbandHigh)
        .with_lossy_compression(false)
        .with_performance_flags(performance_flags)
        .with_alternate_shell("powershell.exe")
        .with_work_dir("C:\\Users\\test-user")
        .with_load_balance_info("tsv://MS Terminal Services Plugin.1.collection")
        .with_administrative_session(true)
        .with_audio_quality_mode(AudioQualityMode::Dynamic)
        .build()
        .expect("valid generic configuration");

    assert_eq!(config.connector().platform, MajorPlatformType::WINDOWS);
    assert_eq!(config.connector().minor_platform, MinorPlatformType::WINDOWS_NT);
    assert_eq!(config.connector().keyboard_layout, 0x0000_0409);
    assert_eq!(config.connector().connection_type, ConnectionType::BroadbandHigh);
    assert!(
        !config
            .connector()
            .bitmap
            .as_ref()
            .expect("bitmap config")
            .lossy_compression
    );
    assert_eq!(config.connector().performance_flags, performance_flags);
    assert_eq!(config.connector().alternate_shell, "powershell.exe");
    assert_eq!(config.connector().work_dir, "C:\\Users\\test-user");
    assert_eq!(
        config.load_balance_info(),
        Some("tsv://MS Terminal Services Plugin.1.collection")
    );
    assert!(config.administrative_session());
    assert_eq!(config.audio_quality_mode(), AudioQualityMode::Dynamic);
    assert_eq!(
        config.properties().get::<&str>("loadbalanceinfo"),
        Some("tsv://MS Terminal Services Plugin.1.collection")
    );
    assert_eq!(config.properties().get::<bool>("administrative session"), Some(true));
    assert_eq!(config.properties().get::<u32>("audioqualitymode"), Some(0));
}

#[test]
fn rdp_file_maps_routing_admin_and_audio_quality_settings() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com\n\
         username:s:test-user\n\
         ClearTextPassword:s:test-pass\n\
         loadbalanceinfo:s:tsv://MS Terminal Services Plugin.1.collection\n\
         administrative session:i:1\n\
         audioqualitymode:i:1\n",
        &[],
    );

    assert_eq!(
        config.load_balance_info(),
        Some("tsv://MS Terminal Services Plugin.1.collection")
    );
    assert!(config.administrative_session());
    assert_eq!(config.audio_quality_mode(), AudioQualityMode::Medium);
}

#[test]
fn empty_rdp_load_balance_info_clears_an_existing_token() {
    for value in ["", "\r\n"] {
        let mut properties = ironrdp_propertyset::PropertySet::new();
        properties.insert("loadbalanceinfo", value);

        let config = ConfigBuilder::new()
            .with_destination(Destination::from_parts("rdp.example.com", 3389))
            .with_username("test-user")
            .with_password("test-pass")
            .with_client_build(1)
            .with_client_dir("C:\\Windows\\System32")
            .with_client_name("ironrdp-tests")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_load_balance_info("tsv://existing")
            .with_property_set(&properties)
            .expect("valid empty load-balance property")
            .build()
            .expect("valid configuration without a routing token");

        assert!(config.load_balance_info().is_none());
    }
}

#[test]
fn out_of_range_desktop_dimensions_fall_back_to_defaults() {
    let default_config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n",
        &[],
    );
    let invalid_config = parse_config_from_rdp(
        "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\ndesktopwidth:i:-1\ndesktopheight:i:-1\n",
        &[],
    );

    assert_eq!(
        invalid_config.connector().desktop_size.width,
        default_config.connector().desktop_size.width
    );
    assert_eq!(
        invalid_config.connector().desktop_size.height,
        default_config.connector().desktop_size.height
    );
}

// oracle: mutant ConfigBuilder::build giving the minor platform type a default other than UNSPECIFIED.
#[test]
fn minor_platform_defaults_to_unspecified() {
    let config = complete_builder().build().expect("valid configuration");

    assert_eq!(config.connector().minor_platform, MinorPlatformType::UNSPECIFIED);
}

fn complete_builder() -> ConfigBuilder {
    ConfigBuilder::new()
        .with_destination(Destination::new("server.example:3389").unwrap())
        .with_username("user")
        .with_password("password")
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
}

// oracle: mutant Give each connector a private pool, ignore the opt-out or skip the executor entirely.
#[test]
fn a_connection_can_opt_out_of_shared_progressive_workers() {
    use ironrdp_client::{__test_build_connector, __test_progressive_jobs};
    use ironrdp_egfx::pdu::{Codec2Type, GfxPdu, PixelFormat, WireToSurface2Pdu};

    let serial = complete_builder().with_parallel_graphics(false).build().unwrap();
    let default = complete_builder().build().unwrap();
    let mut serial = __test_build_connector(&serial, None).expect("opted-out session");
    let mut first = __test_build_connector(&default, None).expect("first default session");
    let mut second = __test_build_connector(&default, None).expect("second default session");
    let mut serial_send = open_graphics(&mut serial, 1024, 832);
    let mut first_send = open_graphics(&mut first, 1024, 832);
    let mut second_send = open_graphics(&mut second, 1024, 832);
    let frame = GfxPdu::WireToSurface2(WireToSurface2Pdu {
        surface_id: 1,
        codec_id: Codec2Type::RemoteFxProgressive,
        codec_context_id: 1,
        pixel_format: PixelFormat::XRgb,
        bitmap_data: super::progressive::frame(32),
    });
    let before = __test_progressive_jobs();
    serial_send(&frame);
    assert_eq!(__test_progressive_jobs(), before);
    first_send(&frame);
    assert_eq!(__test_progressive_jobs() - before, 32);
    second_send(&frame);
    assert_eq!(__test_progressive_jobs() - before, 64);
}

/// A builder for a local transport, with the destination that transport takes.
#[cfg(windows)]
fn local_transport_builder(hvsocket: bool) -> ConfigBuilder {
    if hvsocket {
        complete_builder()
            .with_destination(Destination::new(WSL_VM_ID).unwrap())
            .with_transport(TransportKind::HvSocket {
                service_id: WSLG_SERVICE_ID.to_owned(),
            })
    } else {
        complete_builder().with_transport(TransportKind::NamedPipe {
            path: r"\\.\pipe\rdp".to_owned(),
        })
    }
}

// oracle: regression #1580 - Windows Sandbox's named pipe takes standard RDP security
// oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdp.c - over AF_VSOCK the WSLg server
// has no TLS certificate and turns NLA off
// oracle: contract with_local_transport_enhanced_security - TLS and CredSSP over a local transport on request
// oracle: mutant the opt-in ignored, or applied to only one of the two local transports
#[cfg(windows)]
#[rstest::rstest]
#[case::named_pipe(false)]
#[case::hvsocket(true)]
fn local_transports_negotiate_enhanced_security_on_request(#[case] hvsocket: bool) {
    let default = local_transport_builder(hvsocket).build().expect("valid");
    assert!(default.connector().enable_standard_rdp_security);
    assert!(!default.connector().enable_credssp);

    let nla = local_transport_builder(hvsocket)
        .with_local_transport_enhanced_security(true)
        .with_credssp(true)
        .build()
        .expect("valid");
    assert!(!nla.connector().enable_standard_rdp_security);
    assert!(nla.connector().enable_credssp);
    assert!(nla.connector().enable_tls);
}

// oracle: contract with_local_transport_enhanced_security - build rejects the option with a transport it cannot
// apply to
// oracle: mutant the option accepted and ignored over TCP
#[cfg(windows)]
#[test]
fn local_transport_enhanced_security_is_rejected_over_tcp() {
    let error = complete_builder()
        .with_local_transport_enhanced_security(true)
        .build()
        .expect_err("TCP always negotiates enhanced security");
    assert!(
        format!("{error:#}").contains("named pipe or Hyper-V socket"),
        "{error:#}"
    );
}

// oracle: regression explicit credentials override username and password inputs regardless of setter order.
#[test]
fn explicit_credentials_override_password_inputs() {
    let config = complete_builder()
        .with_credentials(ironrdp_connector::Credentials::UsernamePassword {
            username: "explicit-user".into(),
            password: "explicit-secret".into(),
        })
        .with_username("ignored-user")
        .with_password("ignored-secret")
        .build()
        .unwrap();
    let ironrdp_connector::Credentials::UsernamePassword { username, password } = &config.connector().credentials
    else {
        panic!("expected explicit password credentials");
    };
    assert_eq!(username, "explicit-user");
    assert_eq!(password, "explicit-secret");
}

fn smart_card_credentials() -> ironrdp_connector::Credentials {
    ironrdp_connector::Credentials::SmartCard {
        pin: "pin-sentinel".into(),
        config: Some(ironrdp_connector::SmartCardIdentity {
            certificate: vec![],
            reader_name: "reader".into(),
            container_name: "container".into(),
            csp_name: "provider".into(),
            key: ironrdp_connector::SmartCardKey::Emulated(vec![]),
        }),
    }
}

// oracle: regression smart-card Kerberos sign-in, no password inputs or TLS-only fallback.
#[test]
fn smart_card_credentials_require_only_credssp() {
    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.insert("ClearTextPassword", "pin-sentinel");
    let config = ConfigBuilder::new()
        .with_property_set(&properties)
        .unwrap()
        .with_destination(Destination::new("server.example:3389").unwrap())
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_credentials(smart_card_credentials())
        .build()
        .unwrap();
    assert!(matches!(
        config.connector().credentials,
        ironrdp_connector::Credentials::SmartCard { .. }
    ));
    assert!(config.connector().enable_credssp);
    assert!(!config.connector().enable_tls);
    assert!(!config.connector().enable_standard_rdp_security);
    assert!(config.properties().clear_text_password().is_none());
}

// oracle: regression smart-card Kerberos sign-in, NTLM-only CredSSP cannot use smart-card credentials.
#[test]
fn smart_card_credentials_select_kerberos_capable_credssp() {
    let config = complete_builder()
        .with_credentials(smart_card_credentials())
        .build()
        .unwrap();
    assert!(config.kerberos_config().is_some());
}

// oracle: regression smart-card Kerberos sign-in, disabled CredSSP must fail explicitly.
#[test]
fn smart_card_credentials_reject_disabled_credssp() {
    let result = complete_builder()
        .with_credentials(smart_card_credentials())
        .with_credssp(false)
        .build();
    assert!(result.unwrap_err().to_string().contains("requires CredSSP"));
}

// oracle: regression smart-card PIN secrecy, a target PIN is never a gateway password.
#[test]
fn smart_card_credentials_reject_gateway_password_reuse() {
    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.set_gateway_credentials_source(GatewayCredentialsSource::UseServerCredentials);
    let result = complete_builder()
        .with_property_set(&properties)
        .unwrap()
        .with_credentials(smart_card_credentials())
        .with_password("pin-sentinel")
        .with_transport(TransportKind::Gateway {
            endpoint: "gateway.example:443".into(),
            prefer_direct: false,
        })
        .build();
    let error = result.unwrap_err().to_string();
    assert!(error.contains("cannot reuse a smart-card PIN"));
    assert!(!error.contains("pin-sentinel"));
}

fn smart_card_sequence(
    key: ironrdp_connector::SmartCardKey,
) -> ironrdp_connector::ConnectorResult<(
    ironrdp_connector::credssp::CredsspSequence,
    ironrdp_connector::sspi::credssp::TsRequest,
)> {
    use ironrdp_connector::credssp::{CredsspAuth, CredsspSequence};

    let certificate = picky::pem::parse_pem(include_str!("../certs/server-cert.pem"))
        .unwrap()
        .data()
        .to_vec();
    CredsspSequence::init(
        ironrdp_connector::Credentials::SmartCard {
            pin: "pin-sentinel".into(),
            config: Some(ironrdp_connector::SmartCardIdentity {
                certificate,
                reader_name: "reader".into(),
                container_name: "container".into(),
                csp_name: "provider".into(),
                key,
            }),
        },
        None,
        ironrdp_pdu::nego::SecurityProtocol::HYBRID,
        "server.example.invalid".into(),
        vec![0x42; 32],
        CredsspAuth::Negotiate(Some(KerberosConfig::new_with_kdc_url(None, "client".into()).unwrap())),
    )
}

// oracle: regression native smart-card Kerberos sign-in, Windows keys need not be exported.
#[cfg(windows)]
#[test]
fn smart_card_backend_accepts_native_windows_keys() {
    smart_card_sequence(ironrdp_connector::SmartCardKey::Device(
        ironrdp_connector::sspi::SmartCardType::WindowsNative,
    ))
    .unwrap();
}

// oracle: regression smart-card Kerberos sign-in and spec RFC 4178 §4.2.1 mechanism OIDs.
#[test]
fn smart_card_backend_preserves_emulation_with_kerberos() {
    use ironrdp_connector::sspi::generator::GeneratorState;

    let key = picky::key::PrivateKey::from_pem_str(include_str!("../certs/server-key.pem"))
        .unwrap()
        .to_pkcs1()
        .unwrap();
    let (mut sequence, request) = smart_card_sequence(ironrdp_connector::SmartCardKey::Emulated(key)).unwrap();
    let result = {
        let mut generator = sequence.process_ts_request(request);
        let GeneratorState::Completed(result) = generator.start() else {
            panic!("the initial SPNEGO offer requires no KDC request");
        };
        result.unwrap()
    };
    let mut output = ironrdp_core::WriteBuf::new();
    sequence.handle_process_result(result, &mut output).unwrap();
    let token = output.filled();
    assert!(!token.windows(8).any(|window| window == b"NTLMSSP\0"));
    let kerberos_oid = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x12, 0x01, 0x02, 0x02];
    assert!(token.windows(kerberos_oid.len()).any(|window| window == kerberos_oid));
}

#[test]
fn reliable_udp_is_opt_in() {
    let config = complete_builder().build().expect("default config");
    assert!(!config.udp_transport_enabled());

    let config = complete_builder()
        .with_udp_transport(true)
        .build()
        .expect("UDP-enabled config");
    assert!(config.udp_transport_enabled());
}

#[test]
fn udp_offer_defaults_to_version_3_and_can_be_lowered() {
    let config = complete_builder().build().expect("default config");
    assert_eq!(config.udp_offer_version(), UdpVersion::V3);

    for version in [UdpVersion::V1, UdpVersion::V2, UdpVersion::V3] {
        let config = complete_builder()
            .with_udp_offer_version(version)
            .build()
            .expect("config with a UDP offer version");
        assert_eq!(config.udp_offer_version(), version);
    }
}

fn null_decoder() -> Option<H264DecoderFactory> {
    Some(H264DecoderFactory::new(|| None))
}

#[test]
fn rdp_version_defaults_to_5_plus_and_can_be_raised() {
    let config = complete_builder().build().expect("default config");
    assert_eq!(config.connector().rdp_version, ironrdp_pdu::gcc::RdpVersion::V5_PLUS);

    let config = complete_builder()
        .with_rdp_version(ironrdp_pdu::gcc::RdpVersion::V10_12)
        .build()
        .expect("config with an RDP version");
    assert_eq!(config.connector().rdp_version, ironrdp_pdu::gcc::RdpVersion::V10_12);
}

/// The time zone sent: one set with `with_time_zone` first, then the local one unless turned off, else UTC.
// oracle: mutant the explicit time zone, the opt-out or the local default dropped or reordered (the local zone is the
// host's, so a dropped local default is caught only on a host whose zone can be read, where its names tell it from UTC)
#[test]
fn time_zone_follows_the_explicit_zone_then_the_local_zone() {
    use ironrdp_pdu::rdp::client_info::{DynamicTimeZone, TimezoneInfo};

    let time_zone = |builder: ConfigBuilder| {
        let config = builder.build().expect("time zone config");
        (
            config.connector().timezone_info.clone(),
            config.connector().dynamic_time_zone.clone(),
        )
    };
    let property = |value: i64| {
        let mut properties = ironrdp_propertyset::PropertySet::new();
        properties.insert("ironrdp_timezone_redirection", value);
        complete_builder()
            .with_property_set(&properties)
            .expect("valid time zone redirection property")
    };
    let tokyo = (
        TimezoneInfo {
            bias: -540,
            standard_name: "Tokyo Standard Time".to_owned(),
            daylight_name: "Tokyo Daylight Time".to_owned(),
            ..TimezoneInfo::default()
        },
        Some(DynamicTimeZone {
            key_name: "Tokyo Standard Time".to_owned(),
            daylight_time_disabled: false,
        }),
    );
    let utc = (TimezoneInfo::default(), None);
    let local = time_zone(complete_builder().with_local_time_zone(true));

    assert_eq!(time_zone(complete_builder()), local);
    assert_eq!(time_zone(property(1)), local);
    assert_eq!(time_zone(complete_builder().with_local_time_zone(false)), utc);
    assert_eq!(time_zone(property(0)), utc);
    for builder in [
        complete_builder(),
        complete_builder().with_local_time_zone(false),
        property(0),
    ] {
        assert_eq!(
            time_zone(builder.with_time_zone(tokyo.0.clone(), tokyo.1.clone())),
            tokyo
        );
    }
}

// oracle: mutant the graphics pipeline default ignoring the decoder or the opt-outs
#[test]
fn graphics_pipeline_follows_the_h264_decoder() {
    let config = complete_builder().build().expect("default config");
    assert_eq!(
        config.connector().support_dyn_vc_gfx_protocol,
        H264DecoderFactory::platform_default().is_some()
    );

    for (decoder, explicit, enabled) in [
        (null_decoder(), None, true),
        (None, None, false),
        (null_decoder(), Some(false), false),
        (None, Some(true), true),
    ] {
        let mut builder = complete_builder().with_h264_decoder(decoder);
        if let Some(explicit) = explicit {
            builder = builder.with_graphics_pipeline(explicit);
        }
        let config = builder.build().expect("graphics pipeline config");
        assert_eq!(config.connector().support_dyn_vc_gfx_protocol, enabled);
    }

    for (value, enabled) in [(1i64, true), (0, false)] {
        let mut properties = ironrdp_propertyset::PropertySet::new();
        properties.insert("ironrdp_egfx", value);
        for decoder in [null_decoder(), None] {
            let config = complete_builder()
                .with_h264_decoder(decoder)
                .with_property_set(&properties)
                .expect("valid graphics pipeline property")
                .build()
                .expect("graphics pipeline property config");
            assert_eq!(config.connector().support_dyn_vc_gfx_protocol, enabled);
        }
    }
}

// oracle: mutant the configured factory dropped or not called
#[test]
fn the_h264_decoder_factory_is_shared_and_replaceable() {
    let config = complete_builder().build().expect("default config");
    assert_eq!(
        config.channels().h264_decoder.is_some(),
        H264DecoderFactory::platform_default().is_some()
    );
    #[cfg(windows)]
    assert!(
        config.channels().h264_decoder.is_some(),
        "Media Foundation is the Windows default"
    );

    let created = Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let factory = {
        let created = Arc::clone(&created);
        H264DecoderFactory::new(move || {
            created.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            None
        })
    };
    let config = complete_builder()
        .with_h264_decoder(Some(factory))
        .build()
        .expect("config with a decoder");
    let decoder = config.channels().h264_decoder.as_ref().expect("the decoder is kept");
    assert!(decoder.create().is_none());
    assert_eq!(created.load(core::sync::atomic::Ordering::Relaxed), 1);

    let config = complete_builder()
        .with_h264_decoder(None)
        .build()
        .expect("config without a decoder");
    assert!(config.channels().h264_decoder.is_none());
}

/// A decoder that only reports YUV support, for checking what the background start forwards.
struct YuvDecoder;

impl ironrdp_egfx::decode::H264Decoder for YuvDecoder {
    fn decode(&mut self, _data: &[u8]) -> ironrdp_egfx::decode::DecoderResult<ironrdp_egfx::decode::DecodedFrame> {
        Err(ironrdp_egfx::decode::DecoderError::msg("not a real decoder"))
    }

    fn supports_yuv420(&self) -> bool {
        true
    }
}

fn avc420_update(surface_id: u16) -> ironrdp_egfx::pdu::GfxPdu {
    use ironrdp_egfx::pdu::{
        Avc420Region, Codec1Type, GfxPdu, PixelFormat, WireToSurface1Pdu, encode_avc420_bitmap_stream,
    };

    let region = Avc420Region::full_frame(16, 16, 22);
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: ironrdp_pdu::geometry::ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 16,
            bottom: 16,
        },
        bitmap_data: encode_avc420_bitmap_stream(&[region], &[0x00, 0x00, 0x00, 0x01, 0x67]),
    })
}

fn open_graphics(
    connector: &mut ironrdp_connector::ClientConnector,
    width: u16,
    height: u16,
) -> impl FnMut(&ironrdp_egfx::pdu::GfxPdu) + '_ {
    use ironrdp_core::encode_vec;
    use ironrdp_dvc::pdu::{CapabilitiesRequestPdu, CapsVersion, CreateRequestPdu, DrdynvcServerPdu};
    use ironrdp_dvc::{DrdynvcClient, DvcProcessor as _};
    use ironrdp_egfx::client::GraphicsPipelineClient;
    use ironrdp_egfx::pdu::{
        CapabilitiesConfirmPdu, CapabilitiesV107Flags, CapabilitySet, CreateSurfacePdu, GfxPdu, PixelFormat,
    };
    use ironrdp_graphics::zgfx::wrap_uncompressed;
    use ironrdp_svc::SvcProcessor as _;

    const CHANNEL_ID: u32 = 1;

    let drdynvc = connector
        .get_static_channel_processor_mut::<DrdynvcClient>()
        .expect("DRDYNVC processor");

    let open_channel = [
        DrdynvcServerPdu::Capabilities(CapabilitiesRequestPdu::new(CapsVersion::V1, None)),
        DrdynvcServerPdu::Create(CreateRequestPdu::new(CHANNEL_ID, ironrdp_egfx::CHANNEL_NAME.to_owned())),
    ];
    for pdu in &open_channel {
        drdynvc.process(&encode_vec(pdu).expect("encode")).expect("process");
    }

    let mut graphics = drdynvc
        .get_dvc_mut::<GraphicsPipelineClient>()
        .expect("the graphics channel is open");
    let mut send = move |pdu: &GfxPdu| {
        graphics
            .processor_mut()
            .process(CHANNEL_ID, &wrap_uncompressed(&encode_vec(pdu).expect("encode")))
            .expect("process");
    };
    send(&GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(
        &CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::empty(),
        },
    )));
    send(&GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id: 1,
        width,
        height,
        pixel_format: PixelFormat::XRgb,
    }));
    send
}

/// This builds a real session's connector, so it fails if the client stops giving its factory to the graphics pipeline.
/// The decoder is a stand-in, so this checks which decoders are created rather than what they decode.
// oracle: regression #2033
#[test]
fn the_client_creates_a_decoder_for_a_second_h264_surface() {
    use ironrdp_client::__test_build_connector;
    use ironrdp_egfx::pdu::{CreateSurfacePdu, GfxPdu, PixelFormat};

    let created = Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let factory = {
        let created = Arc::clone(&created);
        H264DecoderFactory::new(move || {
            created.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            Some(Box::new(YuvDecoder))
        })
    };
    let config = complete_builder()
        .with_h264_decoder(Some(factory))
        .build()
        .expect("config with a decoder");
    let mut connector = __test_build_connector(&config, None).expect("build connector");
    let mut send = open_graphics(&mut connector, 16, 16);
    send(&GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id: 2,
        width: 16,
        height: 16,
        pixel_format: PixelFormat::XRgb,
    }));
    send(&avc420_update(1));

    // Other channels ask the same factory while the connector is built, so count only what the second surface adds.
    let before_second_surface = created.load(core::sync::atomic::Ordering::Relaxed);
    send(&avc420_update(2));
    assert_eq!(
        created.load(core::sync::atomic::Ordering::Relaxed),
        before_second_surface + 1
    );
}

// oracle: mutant the background start blocking its caller or losing the created decoder
#[test]
fn a_decoder_started_in_background_is_ready_later() {
    let slow = H264DecoderFactory::new(|| {
        std::thread::sleep(core::time::Duration::from_secs(2));
        Some(Box::new(YuvDecoder))
    });
    let started = std::time::Instant::now();
    let mut decoder = slow.create_in_background();
    assert!(
        started.elapsed() < core::time::Duration::from_secs(1),
        "creating the decoder returned at once"
    );
    assert!(
        !decoder.supports_yuv420(),
        "nothing is advertised before the decoder is ready"
    );

    assert!(decoder.wait_until_ready());
    assert!(decoder.supports_yuv420());
}

// oracle: mutant the default `decode_yuv420_into`, which replaces the caller's picture with a new one
#[test]
fn a_decoder_started_in_background_reuses_the_picture_it_is_given() {
    use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};

    struct ReusingDecoder;

    impl H264Decoder for ReusingDecoder {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("not decoded to RGBA"))
        }

        fn decode_yuv420(&mut self, _data: &[u8]) -> DecoderResult<Yuv420Frame> {
            Err(DecoderError::msg("not decoded to new planes"))
        }

        fn decode_yuv420_into(&mut self, _data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
            out.refill(2, 2, &[7; 4], 2, &[8], &[9], 1)
        }

        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    let mut decoder = H264DecoderFactory::new(|| Some(Box::new(ReusingDecoder))).create_in_background();
    assert!(decoder.wait_until_ready());
    let mut picture = Yuv420Frame::default();
    decoder
        .decode_yuv420_into(&[0, 0, 0, 1], &mut picture)
        .expect("decoded into the picture");
    assert_eq!(picture.luma_row(1), Some(&[7, 7][..]));
}

// oracle: mutant an unavailable backend reported as ready
#[test]
fn an_unavailable_decoder_is_not_ready() {
    let mut decoder = null_decoder().expect("factory").create_in_background();
    assert!(!decoder.wait_until_ready());
    assert!(!decoder.supports_yuv420());
    assert!(decoder.decode(&[0, 0, 0, 1]).is_err());
}

// oracle: reference mstsc videoplaybackmode:i:0
#[test]
fn video_playback_mode_zero_declines_video() {
    let config = complete_builder()
        .with_h264_decoder(null_decoder())
        .build()
        .expect("video config");
    assert!(config.channels().video.enabled);

    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.insert("videoplaybackmode", 0i64);
    let config = complete_builder()
        .with_h264_decoder(null_decoder())
        .with_property_set(&properties)
        .expect("valid video playback property")
        .build()
        .expect("video playback property config");
    assert!(!config.channels().video.enabled);
    // The graphics pipeline keeps the decoder.
    assert!(config.channels().h264_decoder.is_some());
    assert!(config.connector().support_dyn_vc_gfx_protocol);
}

#[test]
fn audio_endpoint_redirection_follows_its_properties() {
    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Overview (the channels only when the setting is on)
    let config = complete_builder().build().expect("default config");
    assert!(!config.channels().audio_endpoints.enabled);
    assert!(!config.channels().audio_endpoints.sync_server_default_device);
    // oracle: mutant the audio endpoint redirection properties ignored

    let mut properties = ironrdp_propertyset::PropertySet::new();
    for name in [
        "ironrdp_redirectmultipleaudiodevices",
        "ironrdp_syncserverdefaultaudiodevice",
    ] {
        properties.insert(name, 1i64);
    }
    let config = complete_builder()
        .with_property_set(&properties)
        .expect("valid audio endpoint properties")
        .build()
        .expect("audio endpoint property config");
    assert!(config.channels().audio_endpoints.enabled);
    assert!(config.channels().audio_endpoints.sync_server_default_device);
}

#[test]
fn udp_and_graphics_pipeline_cli_flags_reach_the_config() {
    let rdp = "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n";

    let config = parse_config_from_rdp(rdp, &[]);
    assert!(!config.udp_transport_enabled());
    assert_eq!(config.udp_offer_version(), UdpVersion::V3);
    assert_eq!(
        config.connector().support_dyn_vc_gfx_protocol,
        H264DecoderFactory::platform_default().is_some()
    );

    let config = parse_config_from_rdp(rdp, &["--udp", "--udp-offer", "2", "--egfx"]);
    assert!(config.udp_transport_enabled());
    assert_eq!(config.udp_offer_version(), UdpVersion::V2);
    assert!(config.connector().support_dyn_vc_gfx_protocol);

    let config = parse_config_from_rdp(rdp, &["--egfx=false"]);
    assert!(!config.connector().support_dyn_vc_gfx_protocol);

    let config = parse_config_from_rdp(rdp, &["--udp", "--udp-offer", "1"]);
    assert_eq!(config.udp_offer_version(), UdpVersion::V1);
}

/// Where `bitmapcachepersistenable:i:1` puts the cache, derived from the documented location
/// rather than from `default_cache_path`.
fn documented_default_cache_path() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };

    #[cfg(windows)]
    {
        absolute("LOCALAPPDATA").map(|dir| dir.join("IronRDP").join("egfx-cache.bin"))
    }

    #[cfg(not(windows))]
    {
        absolute("XDG_CACHE_HOME")
            .or_else(|| absolute("HOME").map(|home| home.join(".cache")))
            .map(|dir| dir.join("ironrdp").join("egfx-cache.bin"))
    }
}

#[test]
fn bitmap_cache_persistence_reaches_the_graphics_cache() {
    // oracle: reference Microsoft RDP file settings (bitmapcachepersistenable 1 caches bitmaps on
    // the local computer, 0 does not); off without the key is mutant (desktop pixels written to disk
    // without being asked), unlike mstsc; the default location is mutant (a path other than the one
    // default_cache_path documents)
    let rdp = "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n";
    assert_eq!(parse_config_from_rdp(rdp, &[]).channels().egfx_persistent_cache, None);

    let enabled = format!("{rdp}bitmapcachepersistenable:i:1\n");
    assert_eq!(
        parse_config_from_rdp(&enabled, &[]).channels().egfx_persistent_cache,
        documented_default_cache_path()
    );
    assert_eq!(
        parse_config_from_rdp(&enabled, &["--egfx-cache", "explicit.bin"])
            .channels()
            .egfx_persistent_cache,
        Some(PathBuf::from("explicit.bin"))
    );

    let disabled = format!("{rdp}bitmapcachepersistenable:i:0\n");
    assert_eq!(
        parse_config_from_rdp(&disabled, &[]).channels().egfx_persistent_cache,
        None
    );
    // The command line is applied after the .rdp file, so an explicit path still wins.
    assert_eq!(
        parse_config_from_rdp(&disabled, &["--egfx-cache", "explicit.bin"])
            .channels()
            .egfx_persistent_cache,
        Some(PathBuf::from("explicit.bin"))
    );
}

#[test]
fn udp_offer_without_udp_is_rejected() {
    let rdp = "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n";

    let error = parse_config_from_rdp_result(rdp, &["--udp-offer", "2"])
        .expect_err("--udp-offer is only used with --udp, so it must not be accepted alone");
    assert!(error.to_string().contains("required arguments"), "{error:?}");
    assert!(error.to_string().contains("--udp"), "{error:?}");

    // Turning UDP off explicitly leaves nothing to be surprised by.
    let config = parse_config_from_rdp(rdp, &["--udp=false", "--udp-offer", "2"]);
    assert!(!config.udp_transport_enabled());
}

#[test]
fn udp_offer_requires_udp_in_rpc_mode() {
    let error = ViewerConfig::parse_from(["ironrdp-viewer", "--rpc", "--udp-offer", "2"])
        .err()
        .expect("clap must validate UDP arguments before entering RPC mode");
    assert!(error.to_string().contains("required arguments"), "{error:?}");
    assert!(error.to_string().contains("--udp"), "{error:?}");

    assert!(ViewerConfig::parse_from(["ironrdp-viewer", "--rpc", "--udp=false", "--udp-offer", "2",]).is_ok());
}

#[test]
fn remote_application_mode_requires_remote_programs_support() {
    let error = complete_builder()
        .with_remote_application_mode(true)
        .with_rail_support_level(RailSupportLevel::empty())
        .build()
        .expect_err("RemoteApp must require remote programs support");

    assert!(error.to_string().contains("RAIL support level"), "{error:?}");
}

// oracle: spec MS-RDPERP §2.2.2.10.1 (the client sends Language Profile Information only when
// both endpoints advertise TS_RAIL_LEVEL_LANGUAGE_IME_SYNC_SUPPORTED)
#[cfg(windows)]
#[test]
fn viewer_remote_app_advertises_language_sync() {
    let config = parse_config_from([
        "ironrdp-viewer",
        "-u",
        "test-user",
        "-p",
        "test-pass",
        "--remote-app",
        "notepad",
        "rdp.example.com",
    ])
    .expect("valid RemoteApp configuration");

    let level = config.connector().rail_support_level;
    assert!(level.contains(RailSupportLevel::SUPPORTED | RailSupportLevel::LANGUAGE_IME_SYNC_SUPPORTED));
}

#[test]
fn remote_application_mode_is_preserved_in_properties() {
    let config = complete_builder()
        .with_remote_application_mode(true)
        .build()
        .expect("valid RemoteApp configuration");

    assert!(config.connector().remote_application_mode);
    assert_eq!(config.properties().remote_application_mode(), Some(true));
}

#[test]
fn monitor_layout_is_preserved_in_connector_configuration() {
    let monitor_layout = ClientMonitorData {
        monitors: vec![Monitor {
            left: 0,
            top: 0,
            right: 1_919,
            bottom: 1_079,
            flags: MonitorFlags::PRIMARY,
        }],
    };
    let config = complete_builder()
        .with_desktop_width(1_920)
        .with_desktop_height(1_080)
        .with_monitor_layout(monitor_layout.clone())
        .build()
        .expect("valid monitor layout configuration");

    assert_eq!(config.connector().monitor_layout.as_ref(), Some(&monitor_layout));
}

// oracle: reference Supported RDP properties, audiomode (https://learn.microsoft.com/azure/virtual-desktop/rdp-properties: 0 plays sounds on the local device)
#[test]
fn with_audio_mode_redirect_enables_playback_channel() {
    use ironrdp_cfg::AudioMode;

    let config = complete_builder()
        .with_audio_mode(AudioMode::RedirectToClient)
        .build()
        .expect("valid configuration");

    assert_eq!(
        config.connector().audio_playback_mode(),
        ironrdp_connector::AudioPlaybackMode::Client
    );
    assert!(config.channels().sound);
    assert_eq!(
        config.properties().audio_mode().unwrap(),
        Some(AudioMode::RedirectToClient)
    );
}

// oracle: reference Supported RDP properties, audiomode (https://learn.microsoft.com/azure/virtual-desktop/rdp-properties: 1 plays sounds in the remote session)
#[test]
fn with_audio_mode_play_on_server_disables_local_playback() {
    use ironrdp_cfg::AudioMode;

    let config = complete_builder()
        .with_audio_mode(AudioMode::PlayOnServer)
        .build()
        .expect("valid configuration");

    assert_eq!(
        config.connector().audio_playback_mode(),
        ironrdp_connector::AudioPlaybackMode::Server
    );
    assert!(!config.channels().sound);
    assert_eq!(config.properties().audio_mode().unwrap(), Some(AudioMode::PlayOnServer));
}

// oracle: reference Supported RDP properties, audiomode (https://learn.microsoft.com/azure/virtual-desktop/rdp-properties: 2 plays no sounds)
#[test]
fn with_audio_mode_disabled_suppresses_sound_channel() {
    use ironrdp_cfg::AudioMode;

    let config = complete_builder()
        .with_audio_mode(AudioMode::Disabled)
        .build()
        .expect("valid configuration");

    assert_eq!(
        config.connector().audio_playback_mode(),
        ironrdp_connector::AudioPlaybackMode::Disabled
    );
    assert!(!config.channels().sound);
    assert_eq!(config.properties().audio_mode().unwrap(), Some(AudioMode::Disabled));
}

#[test]
fn with_audio_capture_enables_client_info_flag_and_channel() {
    use ironrdp_cfg::AudioCaptureMode;

    let config = complete_builder()
        .with_audio_capture(true)
        .build()
        .expect("valid configuration");

    assert!(config.connector().enable_audio_capture);
    assert!(config.channels().audio_capture);
    assert_eq!(
        config.properties().audio_capture_mode().unwrap(),
        Some(AudioCaptureMode::CaptureFromClient)
    );
}

// oracle: spec crates/ironrdp-viewer/README.md §`.rdp` file support (ironrdp_audio* keys)
#[test]
fn rdp_audio_properties_select_devices_and_latency() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com
username:s:test-user
ClearTextPassword:s:test-pass
ironrdp_audiooutputdevice:s:Headphones
ironrdp_audioinputdevice:s:wasapi:{0.0.1.00000000}.{mic}
ironrdp_audiolatency:i:250
",
        &[],
    );

    let audio = &config.channels().audio;
    assert_eq!(audio.output_device.as_deref(), Some("Headphones"));
    assert_eq!(audio.input_device.as_deref(), Some("wasapi:{0.0.1.00000000}.{mic}"));
    assert_eq!(audio.latency, Some(core::time::Duration::from_millis(250)));
}

// oracle: spec crates/ironrdp-viewer/README.md §`.rdp` file support (ironrdp_audiolatency is a duration)
#[test]
fn negative_rdp_audio_latency_is_rejected() {
    let result = parse_config_from_rdp_result(
        "full address:s:rdp.example.com
username:s:test-user
ClearTextPassword:s:test-pass
ironrdp_audiolatency:i:-5
",
        &[],
    );

    assert!(result.is_err());
}

// oracle: property round-trip
#[test]
fn audio_builder_settings_round_trip_through_the_property_set() {
    let config = complete_builder()
        .with_audio_output_device(Some("Speakers".to_owned()))
        .with_audio_input_device(Some("Array".to_owned()))
        .with_audio_latency(core::time::Duration::from_millis(150))
        .build()
        .expect("valid configuration");

    let reparsed = complete_builder()
        .with_property_set(config.properties())
        .expect("valid properties")
        .build()
        .expect("valid configuration");

    assert_eq!(reparsed.channels().audio, config.channels().audio);
    assert_eq!(config.channels().audio.output_device.as_deref(), Some("Speakers"));
}

// oracle: spec crates/ironrdp-viewer/README.md §`.rdp` file support (property precedence)
#[test]
fn viewer_audio_flags_override_rdp_properties() {
    let config = parse_config_from_rdp(
        "full address:s:rdp.example.com
username:s:test-user
ClearTextPassword:s:test-pass
ironrdp_audiooutputdevice:s:Headphones
ironrdp_audiolatency:i:250
",
        &[
            "--audio-output-device",
            "Speakers",
            "--audio-input-device",
            "Array",
            "--audio-latency",
            "60",
        ],
    );

    let audio = &config.channels().audio;
    assert_eq!(audio.output_device.as_deref(), Some("Speakers"));
    assert_eq!(audio.input_device.as_deref(), Some("Array"));
    assert_eq!(audio.latency, Some(core::time::Duration::from_millis(60)));
}

#[test]
fn camerastoredirect_selects_redirected_cameras() {
    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.insert("camerastoredirect", r"*; -\\?\usb#vid_0001 ;Front Camera;");

    let config = complete_builder()
        .with_property_set(&properties)
        .expect("valid camera selection")
        .build()
        .expect("valid configuration");

    let cameras = &config.channels().cameras;
    assert!(cameras.is_enabled());
    assert!(cameras.redirect_all);
    assert_eq!(cameras.include, ["Front Camera"]);
    assert_eq!(cameras.exclude, [r"\\?\usb#vid_0001"]);
    assert!(cameras.encode_video);
    assert!(cameras.selects(r"\\?\usb#vid_0002", "Rear Camera"));
    assert!(!cameras.selects(r"\\?\USB#VID_0001", "Excluded Camera"));

    let mut explicit = ironrdp_client::camera::CameraConfig::default();
    explicit.apply_rdp_value("front camera");
    assert!(!explicit.redirect_all);
    assert!(explicit.selects(r"\\?\usb#vid_0003", "Front Camera"));
    assert!(!explicit.selects(r"\\?\usb#vid_0002", "Rear Camera"));
    assert!(!ironrdp_client::camera::CameraConfig::default().is_enabled());
}

#[test]
fn with_audio_capture_disabled_clears_channel() {
    use ironrdp_cfg::AudioCaptureMode;

    let config = complete_builder()
        .with_audio_capture(true)
        .with_audio_capture(false)
        .build()
        .expect("valid configuration");

    assert!(!config.connector().enable_audio_capture);
    assert!(!config.channels().audio_capture);
    assert_eq!(
        config.properties().audio_capture_mode().unwrap(),
        Some(AudioCaptureMode::Disabled)
    );
}

const RDP_TARGET: &str = "full address:s:rdp.example.com\nusername:s:test-user\nClearTextPassword:s:test-pass\n";

// oracle: mutant a session bpp outside 16 and 32 must map to the nearest depth IronRDP renders (no document decides
// the mapping; it is this client's choice), and ironrdp_colordepth must keep precedence
#[test]
fn session_bpp_selects_the_closest_supported_color_depth() {
    let color_depth = |rdp: &str| {
        parse_config_from_rdp(&format!("{RDP_TARGET}{rdp}"), &[])
            .connector()
            .bitmap
            .as_ref()
            .expect("bitmap config")
            .color_depth
    };

    assert_eq!(color_depth("session bpp:i:15\n"), 16);
    assert_eq!(color_depth("session bpp:i:24\n"), 32);
    assert_eq!(color_depth("session bpp:i:16\n"), 16);
    // The IronRDP-specific color depth takes precedence.
    assert_eq!(color_depth("session bpp:i:16\nironrdp_colordepth:i:32\n"), 32);

    assert!(parse_config_from_rdp_result(&format!("{RDP_TARGET}session bpp:i:12\n"), &[]).is_err());
}

#[test]
fn rdp_file_maps_device_scale_factor_and_connection_type() {
    use ironrdp_pdu::gcc::ConnectionType;

    let config = parse_config_from_rdp(
        &format!("{RDP_TARGET}desktopscalefactor:i:150\ndevicescalefactor:i:140\nconnection type:i:2\n"),
        &[],
    );
    assert_eq!(config.connector().desktop_scale_factor, 150);
    assert_eq!(config.connector().device_scale_factor, Some(140));
    assert_eq!(config.connector().connection_type, ConnectionType::BroadbandLow);

    for invalid in [
        "devicescalefactor:i:120\n",
        "connection type:i:0\n",
        "connection type:i:8\n",
    ] {
        assert!(
            parse_config_from_rdp_result(&format!("{RDP_TARGET}{invalid}"), &[]).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn builder_display_attributes_reach_connector_configuration() {
    use ironrdp_pdu::gcc::{ClientMonitorExtendedData, ExtendedMonitorInfo, MonitorOrientation};

    let monitor_extended = ClientMonitorExtendedData {
        extended_monitors_info: vec![ExtendedMonitorInfo {
            physical_width: 0,
            physical_height: 0,
            orientation: MonitorOrientation::Portrait,
            desktop_scale_factor: 125,
            device_scale_factor: 100,
        }],
    };
    let config = ConfigBuilder::new()
        .with_destination(Destination::from_parts("rdp.example.com", 3389))
        .with_username("test-user")
        .with_password("test-pass")
        .with_client_build(1)
        .with_client_dir("C:\\Windows\\System32")
        .with_client_name("ironrdp-tests")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_desktop_scale_factor(125)
        .with_device_scale_factor(140)
        .with_desktop_physical_size(600, 340)
        .with_desktop_orientation(MonitorOrientation::LandscapeFlipped)
        .with_monitor_layout(ClientMonitorData {
            monitors: vec![Monitor {
                left: 0,
                top: 0,
                right: 1_023,
                bottom: 767,
                flags: MonitorFlags::PRIMARY,
            }],
        })
        .with_monitor_extended_layout(monitor_extended.clone())
        .with_max_touch_contacts(20)
        .build()
        .expect("valid display configuration");

    let connector = config.connector();
    assert_eq!(connector.device_scale_factor, Some(140));
    assert_eq!(connector.desktop_physical_size, Some((600, 340)));
    assert_eq!(
        connector.desktop_orientation,
        Some(MonitorOrientation::LandscapeFlipped)
    );
    assert_eq!(connector.monitor_extended_layout, Some(monitor_extended));
    assert_eq!(config.channels().max_touch_contacts, 20);
    assert_eq!(config.properties().get::<u32>("devicescalefactor"), Some(140));
}

// oracle: spec crates/ironrdp-rdpeusb-native/README.md §Device selection
#[test]
fn property_set_selects_usb_devices() {
    use ironrdp_client::usb::UsbDeviceMatch;

    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.set_usb_devices_to_redirect(r"USB\VID_2E8A&PID_000A\E66038B7135F2B2E;-USB\VID_046D&PID_C52B");

    let config = complete_builder()
        .with_property_set(&properties)
        .expect("valid USB property")
        .build()
        .expect("valid configuration");
    let usb = config.channels().usb.as_ref().expect("USB redirection is enabled");
    assert_eq!(
        usb.devices,
        [UsbDeviceMatch::InstanceId(
            r"USB\VID_2E8A&PID_000A\E66038B7135F2B2E".to_owned()
        )]
    );
    assert_eq!(
        usb.exclude,
        [UsbDeviceMatch::VidPid {
            vendor_id: 0x046d,
            product_id: 0xc52b,
        }]
    );
}

// oracle: spec crates/ironrdp-rdpeusb-native/README.md §Device selection
#[test]
fn property_set_without_usb_devices_disables_usb() {
    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.set_usb_devices_to_redirect("{36fc9e60-c465-11cf-8056-444553540000}");

    let config = complete_builder()
        .with_property_set(&properties)
        .expect("valid USB property")
        .build()
        .expect("valid configuration");
    assert!(config.channels().usb.is_none());
}

// oracle: spec crates/ironrdp-rdpeusb-native/README.md §Device selection
#[test]
fn property_set_rejects_invalid_usb_devices() {
    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.set_usb_devices_to_redirect(r"USB\VID_XYZ&PID_0001");

    assert!(ConfigBuilder::from_property_set(&properties).is_err());
}

#[test]
fn explicit_kerberos_config_clears_kdc_proxy_properties() {
    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.set_kdc_proxy_name("kdc.example.com");
    properties.set_kdc_proxy_url("https://kdc.example.com/KdcProxy");

    let config = complete_builder()
        .with_property_set(&properties)
        .expect("valid KDC proxy properties")
        .with_kerberos_config(KerberosConfig {
            kdc_resolution: KdcResolution::IAKerb,
            hostname: "client".to_owned(),
        })
        .build()
        .expect("valid configuration");

    assert!(config.properties().kdc_proxy_name().is_none());
    assert!(config.properties().kdc_proxy_url().is_none());
}

/// `package/wslg.rdp` as WSLg ships it, which WSLGd passes to msrdc as the last argument.
#[cfg(windows)]
const WSLG_RDP: &str = "audiocapturemode:i:2\r\nauthentication level:i:0\r\ndisableconnectionsharing:i:1\r\nenablecredsspsupport:i:0\r\nhvsocketenabled:i:1\r\nremoteapplicationmode:i:1\r\nremoteapplicationprogram:s:dummy-entry";
#[cfg(windows)]
const WSL_VM_ID: &str = "932101f1-54bf-4de3-8c76-29aadf8b8b10";
/// WSLGd's service ID template `%08X-FACB-11E6-BD58-64006A7986D3` for `AF_VSOCK` port 1.
#[cfg(windows)]
const WSLG_SERVICE_ID: &str = "00000001-FACB-11E6-BD58-64006A7986D3";

/// The `.rdp` file plus the `/v:{VMId}` and `/hvsocketserviceid:{ServiceId}` that WSLGd adds on msrdc's command line.
#[cfg(windows)]
fn wslg_launch_rdp() -> String {
    format!("{WSLG_RDP}\r\nfull address:s:{WSL_VM_ID}\r\nhvsocketserviceid:s:{WSLG_SERVICE_ID}\r\n")
}

// oracle: reference microsoft/wslg@6942bb534b53:WSLGd/main.cpp
#[cfg(windows)]
#[test]
fn wslg_launch_settings_select_the_hvsocket_transport_to_the_vm() {
    let config = parse_config_from_rdp(&wslg_launch_rdp(), &[]);

    assert!(
        matches!(config.transport(), Transport::HvSocket { service_id } if service_id == WSLG_SERVICE_ID),
        "{:?}",
        config.transport()
    );
    assert_eq!(config.destination().name(), WSL_VM_ID);
}

// oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdp.c
#[cfg(windows)]
#[test]
fn hvsocket_offers_only_standard_rdp_security() {
    // Over AF_VSOCK the WSLg server has no TLS certificate and turns NLA off, so it accepts only PROTOCOL_RDP.
    let config = parse_config_from_rdp(&wslg_launch_rdp(), &[]);
    let mut connector = ironrdp_client::__test_build_connector(&config, None).expect("build connector");

    let mut buffer = ironrdp_core::WriteBuf::default();
    ironrdp_connector::Sequence::step_no_input(&mut connector, &mut buffer).expect("encode the connection request");
    let request =
        ironrdp_core::decode::<ironrdp_pdu::x224::X224<ironrdp_pdu::nego::ConnectionRequest>>(buffer.filled())
            .expect("decode the connection request");

    assert_eq!(request.0.protocol, ironrdp_pdu::nego::SecurityProtocol::empty());
}

// oracle: reference microsoft/wslg@6942bb534b53:WSLGd/main.cpp
#[cfg(windows)]
#[test]
fn hvsocket_needs_no_credentials() {
    // WSLGd launches msrdc without a user name or password.
    let builder = ConfigBuilder::new()
        .with_destination(Destination::new(WSL_VM_ID).unwrap())
        .with_transport(TransportKind::HvSocket {
            service_id: WSLG_SERVICE_ID.to_owned(),
        });

    let missing = builder.missing();

    assert!(!missing.contains(&MissingField::Username), "{missing:?}");
    assert!(!missing.contains(&MissingField::Password), "{missing:?}");
}

// oracle: reference microsoft/wslg@6942bb534b53:WSLGd/main.cpp
#[cfg(windows)]
#[test]
fn hvsocket_without_a_service_id_is_rejected() {
    // A WSLg launch always names the service; without it there is nothing inside the VM to connect to.
    let result = parse_config_from_rdp_result(&format!("{WSLG_RDP}\r\nfull address:s:{WSL_VM_ID}\r\n"), &[]);

    let error = result.expect_err("hvsocketenabled without hvsocketserviceid must fail");
    assert!(format!("{error:#}").contains("hvsocketserviceid"), "{error:#}");
}

// oracle: reference microsoft/wslg@6942bb534b53:WSLGd/main.cpp
#[cfg(windows)]
#[test]
fn hvsocket_rejects_a_server_address_that_is_not_a_vm_id() {
    // WSLGd passes the VM ID from `wslinfo --vm-id` as the server address.
    let result = parse_config_from_rdp_result(
        &format!("{WSLG_RDP}\r\nfull address:s:wsl.example\r\nhvsocketserviceid:s:{WSLG_SERVICE_ID}\r\n"),
        &[],
    );

    let error = result.expect_err("a host name is not a VM ID");
    assert!(format!("{error:#}").contains("VM ID"), "{error:#}");
}

/// WSLGd's `WSL2_SHARED_MEMORY_OB_DIRECTORY`, which it passes to msrdc as `/wslgsharedmemorypath:`. Object names
/// are case-sensitive here, so the VM ID's case must reach the client unchanged.
#[cfg(windows)]
const WSLG_SHARED_MEMORY_DIRECTORY: &str = r"WSL\{932101F1-54bf-4DE3-8c76-29aadf8b8b10}\wslg";

// oracle: reference microsoft/wslg@6942bb534b53:WSLGd/main.cpp
#[cfg(windows)]
#[test]
fn viewer_wslg_shared_memory_path_reaches_the_client_unchanged() {
    let config = parse_config_from_rdp(
        &wslg_launch_rdp(),
        &["--wslg-shared-memory-path", WSLG_SHARED_MEMORY_DIRECTORY],
    );

    assert_eq!(
        config.properties().wslg_shared_memory_path(),
        Some(WSLG_SHARED_MEMORY_DIRECTORY)
    );
    // The client opens the graphics redirection channel only for RemoteApp sessions.
    assert_eq!(config.properties().remote_application_mode(), Some(true));
}

// oracle: mutant the property-override parser splitting the value on `\` or `:`, or dropping `{}`
#[cfg(windows)]
#[test]
fn viewer_wslg_shared_memory_path_property_override_reaches_the_client_unchanged() {
    let config = parse_config_from_rdp(
        &wslg_launch_rdp(),
        &[
            "--prop",
            &format!("wslgsharedmemorypath:s:{WSLG_SHARED_MEMORY_DIRECTORY}"),
        ],
    );

    assert_eq!(
        config.properties().wslg_shared_memory_path(),
        Some(WSLG_SHARED_MEMORY_DIRECTORY)
    );
}

// oracle: mutant the flag silently ignored in RPC mode, where the agent's connect properties configure the session
#[cfg(windows)]
#[test]
fn viewer_rpc_mode_rejects_wslg_shared_memory_path() {
    let Err(error) = ViewerConfig::parse_from([
        "ironrdp-viewer",
        "--rpc",
        "--wslg-shared-memory-path",
        WSLG_SHARED_MEMORY_DIRECTORY,
    ]) else {
        panic!("--rpc takes the path from the connect properties");
    };

    assert!(format!("{error:#}").contains("wslgsharedmemorypath"), "{error:#}");
}

#[cfg(windows)]
#[test]
fn selecting_another_transport_drops_the_hvsocket_properties() {
    // Config::properties must describe the selected transport, or a reparse would reconnect over the Hyper-V socket.
    let config = complete_builder()
        .with_transport(TransportKind::HvSocket {
            service_id: WSLG_SERVICE_ID.to_owned(),
        })
        .with_transport(TransportKind::Direct)
        .build()
        .expect("valid configuration");

    assert!(matches!(config.transport(), Transport::Direct));
    assert_eq!(config.properties().hvsocket_enabled(), None);
    assert_eq!(config.properties().hvsocket_service_id(), None);
}

/// `builder` with the given properties layered on top.
#[cfg(windows)]
fn overlay(
    builder: ConfigBuilder,
    entries: &[(&'static str, ironrdp_propertyset::Value)],
) -> anyhow::Result<ConfigBuilder> {
    let mut properties = ironrdp_propertyset::PropertySet::new();
    for (key, value) in entries {
        properties.insert(*key, value.clone());
    }
    builder.with_property_set(&properties)
}

/// A complete builder that already connects to the WSLg service over a Hyper-V socket.
#[cfg(windows)]
fn wslg_builder() -> ConfigBuilder {
    overlay(
        complete_builder(),
        &[
            ("full address", WSL_VM_ID.into()),
            ("hvsocketenabled", 1i64.into()),
            ("hvsocketserviceid", WSLG_SERVICE_ID.into()),
        ],
    )
    .expect("valid WSLg properties")
}

// oracle: mutant a with_property_set that reads the Hyper-V settings only from the overlay
#[cfg(windows)]
#[test]
fn a_service_id_overlay_retargets_the_hvsocket() {
    const OTHER_SERVICE_ID: &str = "00000002-FACB-11E6-BD58-64006A7986D3";

    let config = overlay(wslg_builder(), &[("hvsocketserviceid", OTHER_SERVICE_ID.into())])
        .expect("valid overlay")
        .build()
        .expect("valid configuration");

    assert!(
        matches!(config.transport(), Transport::HvSocket { service_id } if service_id == OTHER_SERVICE_ID),
        "{:?}",
        config.transport()
    );
    assert_eq!(config.properties().hvsocket_service_id(), Some(OTHER_SERVICE_ID));
}

// oracle: mutant a with_property_set that reads the Hyper-V settings only from the overlay
#[cfg(windows)]
#[test]
fn an_enabled_overlay_uses_the_service_id_already_set() {
    let builder = overlay(
        complete_builder(),
        &[
            ("full address", WSL_VM_ID.into()),
            ("hvsocketserviceid", WSLG_SERVICE_ID.into()),
        ],
    )
    .expect("a service ID alone selects nothing");

    let config = overlay(builder, &[("hvsocketenabled", 1i64.into())])
        .expect("the merged properties name the service")
        .build()
        .expect("valid configuration");

    assert!(
        matches!(config.transport(), Transport::HvSocket { service_id } if service_id == WSLG_SERVICE_ID),
        "{:?}",
        config.transport()
    );
}

// oracle: mutant a with_property_set that keeps the Hyper-V socket after an overlay turns it off
#[cfg(windows)]
#[test]
fn a_disabled_overlay_leaves_the_hvsocket() {
    let config = overlay(
        wslg_builder(),
        &[
            ("hvsocketenabled", 0i64.into()),
            ("full address", "rdp.example.test".into()),
        ],
    )
    .expect("valid overlay")
    .build()
    .expect("valid configuration");

    assert!(
        matches!(config.transport(), Transport::Direct),
        "{:?}",
        config.transport()
    );
}

#[cfg(windows)]
#[test]
fn server_redirection_is_rejected_over_hvsocket() {
    // A redirection target is a network host, which a Hyper-V socket cannot reach.
    let mut config = parse_config_from_rdp(&wslg_launch_rdp(), &[]);
    let redirection = ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu {
        session_id: 1,
        target_net_address: Some("192.0.2.1".into()),
        ..Default::default()
    };

    let error = ironrdp_client::__test_apply_server_redirection(&mut config, &redirection)
        .expect_err("redirection must fail over a Hyper-V socket");
    assert!(error.to_string().contains("Hyper-V socket"), "{error}");
}

// oracle: reference Windows App 2.0.1747.0 msrdc.exe as recorded in crates/ironrdp-w365/PROTOCOL.md §Interactive Entra authentication, Acceptance, where the `.rdp` property `redirectwebsignin` enables web sign-in redirection
// oracle: mutant a `redirectwebsignin` value that can only turn the channel on
#[rstest::rstest]
#[case::enabled(true)]
#[case::disabled(false)]
fn redirectwebsignin_sets_web_sign_in_redirection(#[case] enabled: bool) {
    let mut properties = ironrdp_propertyset::PropertySet::new();
    properties.set_redirect_web_sign_in(enabled);

    // The property set is applied after the explicit setter, so it overrides the opposite choice.
    let config = complete_builder()
        .with_interactive_entra_auth(!enabled)
        .with_property_set(&properties)
        .expect("valid web sign-in property")
        .build()
        .expect("complete config");

    assert_eq!(config.channels().interactive_entra_auth, enabled);
}

// oracle: contract crates/ironrdp-client/README.md, where `with_interactive_entra_auth` writes `redirectwebsignin` like the other channel setters
// oracle: mutant `with_interactive_entra_auth` no longer writing the property
#[rstest::rstest]
#[case::enabled(true)]
#[case::disabled(false)]
fn web_sign_in_redirection_writes_redirectwebsignin(#[case] enabled: bool) {
    let config = complete_builder()
        .with_interactive_entra_auth(!enabled)
        .with_interactive_entra_auth(enabled)
        .build()
        .expect("complete config");

    assert_eq!(config.properties().redirect_web_sign_in(), Some(enabled));
}

// oracle: mutant validating an unused username with smart card credentials
#[test]
fn smart_card_redirection_ignores_the_username() {
    use ironrdp_pdu::rdp::server_redirection::{CbU32StringNullIncluded, ServerRedirectionPdu};

    let mut config = complete_builder()
        .with_credentials(smart_card_credentials())
        .build()
        .unwrap();
    let redirect = ServerRedirectionPdu {
        username: Some(CbU32StringNullIncluded::from_wire_units(vec![0xd800])),
        target_fqdn: Some("target.invalid".into()),
        ..ServerRedirectionPdu::default()
    };
    ironrdp_client::__test_apply_server_redirection(&mut config, &redirect).unwrap();
    assert!(matches!(
        &config.connector().credentials,
        ironrdp_connector::Credentials::SmartCard { .. }
    ));
}
