use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdsext::notify::NotifyClient;

use super::{CHANNEL_ID, dvc_payloads};

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §UI Automation notify, which writes an empty message
#[test]
fn notification_is_an_empty_message() {
    let mut client = NotifyClient::new();
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());

    let messages = client.notify().expect("open channel");

    assert_eq!(dvc_payloads(&messages), [Vec::<u8>::new()]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §UI Automation notify, which fails without a channel
#[test]
fn notification_needs_an_open_channel() {
    let mut client = NotifyClient::new();
    client.start(CHANNEL_ID).expect("start channel");
    client.close(CHANNEL_ID);

    assert!(client.notify().is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdsext/PROTOCOL.md §UI Automation notify, which ignores server data
#[test]
fn server_data_is_ignored() {
    let mut client = NotifyClient::new();
    client.start(CHANNEL_ID).expect("start channel");

    let replies = client.process(CHANNEL_ID, &[0x01, 0x02, 0x03]).expect("process data");

    assert!(replies.is_empty());
}
