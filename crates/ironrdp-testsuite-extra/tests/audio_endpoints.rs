//! The native endpoint list of audio endpoint redirection.

use ironrdp_rdpsnd_native::AudioDeviceInfo;
use ironrdp_rdpsnd_native::endpoints::{mmdevice_guid, to_endpoints};

fn device(id: &str, is_default: bool) -> AudioDeviceInfo {
    AudioDeviceInfo {
        id: id.to_owned(),
        name: format!("Speakers {id}"),
        is_default,
    }
}

// oracle: reference Microsoft Learn "Endpoint ID Strings" ({0.0.0.00000000}.{GUID} for render endpoints)
#[test]
fn the_guid_of_an_mmdevice_endpoint_id_is_found() {
    assert_eq!(
        mmdevice_guid("{0.0.0.00000000}.{b3f8fa53-0004-438e-9003-51a46e139bfc}"),
        Some("{b3f8fa53-0004-438e-9003-51a46e139bfc}")
    );
    assert_eq!(mmdevice_guid("{0.0.0.00000000}.{not-a-guid}"), None);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Device list
#[test]
fn endpoints_without_a_persistent_id_are_skipped() {
    let devices = [device("a", true), device("b", false)];
    let endpoints = to_endpoints(&devices, None, |device| {
        (device.id == "b").then(|| "persistent-b".to_owned())
    });
    let ids: Vec<_> = endpoints.iter().map(|endpoint| endpoint.endpoint_id.as_str()).collect();
    assert_eq!(ids, ["b"]);
    assert_eq!(endpoints[0].persistent_id, "persistent-b");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Device list (the remembered server default is marked instead)
#[test]
fn a_remembered_server_default_replaces_the_system_default() {
    let devices = [device("a", true), device("b", false)];
    let persistent_id = |device: &AudioDeviceInfo| Some(device.id.clone());

    let defaults = |preferred| {
        to_endpoints(&devices, preferred, persistent_id)
            .into_iter()
            .map(|endpoint| (endpoint.endpoint_id, endpoint.is_default))
            .collect::<Vec<_>>()
    };
    assert_eq!(defaults(None), [("a".to_owned(), true), ("b".to_owned(), false)]);
    assert_eq!(defaults(Some("b")), [("a".to_owned(), false), ("b".to_owned(), true)]);
    // A remembered device that is gone leaves the system default.
    assert_eq!(defaults(Some("c")), [("a".to_owned(), true), ("b".to_owned(), false)]);
}
