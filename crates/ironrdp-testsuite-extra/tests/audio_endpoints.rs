//! The native endpoint list of audio endpoint redirection.

use ironrdp_rdpaudio::enumerator::{MAX_NAME_CHARS, MAX_PERSISTENT_ID_CHARS};
use ironrdp_rdpsnd_native::AudioDeviceInfo;
use ironrdp_rdpsnd_native::endpoints::{mmdevice_guid, to_endpoints};
use proptest::prelude::*;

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
    let endpoints = to_endpoints(&devices, None, &|device| {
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
        to_endpoints(&devices, preferred, &persistent_id)
            .into_iter()
            .map(|endpoint| (endpoint.endpoint_id, endpoint.is_default))
            .collect::<Vec<_>>()
    };
    assert_eq!(defaults(None), [("a".to_owned(), true), ("b".to_owned(), false)]);
    assert_eq!(defaults(Some("b")), [("a".to_owned(), false), ("b".to_owned(), true)]);
    // A remembered device that is gone leaves the system default.
    assert_eq!(defaults(Some("c")), [("a".to_owned(), true), ("b".to_owned(), false)]);
}

/// The name and persistent ID `to_endpoints` sends for one device.
fn sent(name: &str, persistent_id: &str) -> (String, String) {
    let devices = [AudioDeviceInfo {
        id: "device".to_owned(),
        name: name.to_owned(),
        is_default: true,
    }];
    let [endpoint] = <[_; 1]>::try_from(to_endpoints(&devices, None, &|_| Some(persistent_id.to_owned()))).unwrap();
    (endpoint.name, endpoint.persistent_id)
}

fn any_char() -> impl Strategy<Value = char> {
    // Mixes ASCII and characters that take two UTF-16 code units.
    prop_oneof![Just('a'), Just('\u{e9}'), Just('\u{1f50a}')]
}

fn any_text() -> impl Strategy<Value = String> {
    // Around both limits.
    prop::collection::vec(any_char(), 0..=300).prop_map(String::from_iter)
}

/// Text of at most `max_units` UTF-16 code units.
fn fitting_text(max_units: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(any_char(), 0..=max_units).prop_map(move |chars| {
        let mut units = 0;
        chars
            .into_iter()
            .take_while(|c| {
                units += c.len_utf16();
                units <= max_units
            })
            .collect()
    })
}

/// Text of more than `min_units` UTF-16 code units.
fn overlong_text(min_units: usize) -> impl Strategy<Value = String> {
    // Every character takes at least one code unit.
    prop::collection::vec(any_char(), min_units + 1..=min_units + 40).prop_map(String::from_iter)
}

proptest! {
    // `proptest!` keeps this comment in a string literal, which must stay ASCII, hence "section" for the sign.
    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md section Device list (at most 259 code units of name and 255 of persistent ID)
    #[test]
    fn sent_names_and_persistent_ids_fit_the_device_list(name in any_text(), persistent_id in any_text()) {
        let (sent_name, sent_id) = sent(&name, &persistent_id);

        prop_assert!(sent_name.encode_utf16().count() <= MAX_NAME_CHARS);
        prop_assert!(sent_id.encode_utf16().count() <= MAX_PERSISTENT_ID_CHARS);
    }

    // oracle: property idempotent
    #[test]
    fn fitting_a_name_and_a_persistent_id_is_idempotent(name in any_text(), persistent_id in any_text()) {
        let (sent_name, sent_id) = sent(&name, &persistent_id);

        prop_assert_eq!(sent(&sent_name, &sent_id), (sent_name, sent_id));
    }

    // oracle: mutant a name that fits cut anyway
    #[test]
    fn a_fitting_name_is_kept_whole(name in fitting_text(MAX_NAME_CHARS), persistent_id in any_text()) {
        let (sent_name, _) = sent(&name, &persistent_id);

        prop_assert_eq!(sent_name, name);
    }

    // oracle: mutant the name cut further than the limit
    #[test]
    fn a_long_name_keeps_its_longest_fitting_prefix(name in overlong_text(MAX_NAME_CHARS), persistent_id in any_text()) {
        let (sent_name, _) = sent(&name, &persistent_id);

        prop_assert!(name.starts_with(&sent_name));
        let next = name.chars().nth(sent_name.chars().count()).expect("a long name is cut");
        prop_assert!(MAX_NAME_CHARS < sent_name.encode_utf16().count() + next.len_utf16());
    }

    // oracle: reference crates/ironrdp-rdpaudio/PROTOCOL.md section Device list (the persistentId sent is the endpoint's own persistent ID); mutant a fitting persistent ID replaced
    #[test]
    fn a_fitting_persistent_id_is_kept(name in any_text(), persistent_id in fitting_text(MAX_PERSISTENT_ID_CHARS)) {
        let (_, sent_id) = sent(&name, &persistent_id);

        prop_assert_eq!(sent_id, persistent_id);
    }
}
