use std::fs;

use ironrdp_client::__test_build_connector;
use ironrdp_client::config::{Config, ConfigBuilder, Destination};
use ironrdp_client::rdsext::SharedPipe;
use ironrdp_client::rdsredir::{UriAllowListSource, UriRedirectionConfig};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_viewer::cli::parse_config_from;
use uuid::Uuid;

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

fn config_from_rdp(content: &str) -> Config {
    let path = std::env::temp_dir().join(format!("ironrdp-client-rds-{}.rdp", Uuid::new_v4()));
    fs::write(&path, content).unwrap();
    // Credentials on the command line keep the viewer from prompting on the console.
    let config = parse_config_from([
        "ironrdp-client".to_owned(),
        "-u".to_owned(),
        "user".to_owned(),
        "-p".to_owned(),
        "password".to_owned(),
        "--rdp-file".to_owned(),
        path.display().to_string(),
    ]);
    let _ = fs::remove_file(&path);
    config.unwrap()
}

fn registered_channels(config: &Config) -> Vec<&'static str> {
    let mut connector = __test_build_connector(config, None).unwrap();
    let drdynvc = connector.get_static_channel_processor_mut::<DrdynvcClient>().unwrap();
    [
        ironrdp_rdsext::shell_execute::CHANNEL_NAME,
        ironrdp_rdsext::remoteapp_aux::CHANNEL_NAME,
        ironrdp_rdsext::notify::CHANNEL_NAME,
        ironrdp_rdsext::named_pipe::CHANNEL_NAME,
        ironrdp_rdsext::monitor_config::CHANNEL_NAME,
    ]
    .into_iter()
    .filter(|name| drdynvc.has_channel_name(name))
    .collect()
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, Allow-list (`UriRedirection`, `UriAllowListState` 1 selecting `UriAllowList`)
#[test]
fn rdp_file_sets_uri_redirection() {
    let config = config_from_rdp(
        "full address:s:server.example\nuriredirection:i:1\nuriallowliststate:i:1\nuriallowlist:s:https://contoso.com|mailto:*\n",
    );

    let uri_redirection = &config.channels().uri_redirection;

    assert!(uri_redirection.enabled);
    assert_eq!(uri_redirection.allow_list_source, UriAllowListSource::Setting);
    assert_eq!(uri_redirection.allow_list, "https://contoso.com|mailto:*");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Monitor configuration, Client behavior (`EnableMonitorIncrementalUpdates`, `EnableMonitorEdid` and `EnableMonitorHdr`)
#[test]
fn rdp_file_sets_monitor_configuration_options() {
    let config = config_from_rdp(
        "full address:s:server.example\nenablemonitorincrementalupdates:i:1\nenablemonitoredid:i:1\nenablemonitorhdr:i:1\n",
    );

    let monitor_configuration = config.channels().monitor_configuration;

    assert!(monitor_configuration.incremental_updates && monitor_configuration.edid && monitor_configuration.hdr);
    assert!(!monitor_configuration.enabled, "no .rdp property enables the channel");
}

// oracle: mutant a Windows App channel registered without its configuration switch
#[test]
fn channels_are_off_by_default() {
    let config = complete_builder().build().unwrap();

    assert!(registered_channels(&config).is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §ShellExecute redirection, Allow-list (the channel is declined while the selected allow-list is empty)
#[test]
fn uri_redirection_without_rules_is_not_registered() {
    let config = complete_builder()
        .with_uri_redirection(UriRedirectionConfig {
            enabled: true,
            allow_list_source: UriAllowListSource::Setting,
            ..UriRedirectionConfig::default()
        })
        .build()
        .unwrap();

    assert!(registered_channels(&config).is_empty());
}

// oracle: mutant a configured channel left unregistered, or RemoteApp auxiliary redirection registered outside RemoteApp mode
#[test]
fn configured_channels_are_registered() {
    let config = complete_builder()
        .with_uri_redirection(UriRedirectionConfig {
            enabled: true,
            allow_list_source: UriAllowListSource::Setting,
            allow_list: "https://contoso.com".to_owned(),
            ..UriRedirectionConfig::default()
        })
        .with_remoteapp_aux_redirection(true)
        .with_uia_notify(true)
        .with_monitor_configuration(true)
        .build()
        .unwrap();

    let mut channels = registered_channels(&config);
    channels.sort_unstable();
    let mut expected = [
        ironrdp_rdsext::shell_execute::CHANNEL_NAME,
        ironrdp_rdsext::notify::CHANNEL_NAME,
        ironrdp_rdsext::monitor_config::CHANNEL_NAME,
    ];
    expected.sort_unstable();
    assert_eq!(channels, expected);
}

// oracle: mutant shared pipes left without the named pipe channel
#[tokio::test]
async fn shared_pipes_register_the_named_pipe_channel() {
    let config = complete_builder()
        .with_named_pipes(vec![SharedPipe {
            name: "pipe".to_owned(),
            target_process_id: 0,
        }])
        .build()
        .unwrap();

    assert_eq!(registered_channels(&config), [ironrdp_rdsext::named_pipe::CHANNEL_NAME]);
}

// oracle: mutant skipping the named pipe channel without a tokio runtime instead of failing the connection
#[test]
fn shared_pipes_outside_a_tokio_runtime_fail_the_connection() {
    let config = complete_builder()
        .with_named_pipes(vec![SharedPipe {
            name: "pipe".to_owned(),
            target_process_id: 0,
        }])
        .build()
        .unwrap();

    assert!(__test_build_connector(&config, None).is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §Allow-list (`UriAllowListState` 2 reads `shellExecuteRedirectionClientSettings.uriAllowList`, skipping elements that are not strings)
#[test]
fn a_broker_allow_list_keeps_only_its_strings() {
    let settings = serde_json::json!({
        "uriAllowList": ["https://contoso.com/*", 7, null, {"rule": "x"}, "mailto:*"],
    });

    assert_eq!(
        ironrdp_client::__test_broker_allow_list(&settings),
        ["https://contoso.com/*", "mailto:*"]
    );
}

// oracle: mutant a missing or non-array `uriAllowList` read as rules
#[test]
fn a_broker_without_an_allow_list_array_gives_no_rules() {
    for settings in [
        serde_json::json!({}),
        serde_json::json!({"uriAllowList": "https://contoso.com/*"}),
    ] {
        assert!(
            ironrdp_client::__test_broker_allow_list(&settings).is_empty(),
            "{settings}"
        );
    }
}
