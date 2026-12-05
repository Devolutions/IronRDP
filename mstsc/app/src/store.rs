//! Reading and writing `.rdp` files, the default profile, and the list of recently used computers.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use ironrdp_propertyset::PropertySet;

use crate::profile::Profile;

const RECENT_LIMIT: usize = 10;
const UTF16_LE_BOM: [u8; 2] = [0xFF, 0xFE];
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// A profile read from a file, with how many of its lines could not be understood.
pub(crate) struct Loaded {
    pub(crate) profile: Profile,
    pub(crate) skipped_lines: usize,
}

pub(crate) fn read_rdp(path: &Path) -> io::Result<Loaded> {
    let bytes = std::fs::read(path)?;
    let text = decode(&bytes)?;
    // Blank lines are legal in a file but are not properties, so they must not count as damage.
    let body = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let parsed = ironrdp_rdpfile::parse(&body);
    Ok(Loaded {
        profile: Profile::from_properties(&parsed.properties),
        skipped_lines: parsed.errors.len(),
    })
}

/// Writes UTF-16 with a byte order mark and CRLF line ends, which is the encoding `mstsc` writes.
pub(crate) fn write_rdp(path: &Path, profile: &Profile) -> io::Result<()> {
    write_properties(path, &profile.to_properties())
}

fn write_properties(path: &Path, properties: &PropertySet) -> io::Result<()> {
    let text = ironrdp_rdpfile::write(properties).replace('\n', "\r\n");
    let mut bytes = UTF16_LE_BOM.to_vec();
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)
}

fn decode(bytes: &[u8]) -> io::Result<String> {
    if let Some(body) = bytes.strip_prefix(&UTF16_LE_BOM) {
        if !body.len().is_multiple_of(2) {
            return Err(invalid("the UTF-16 text ends in the middle of a character"));
        }
        let units = body
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        return String::from_utf16(&units).map_err(|_| invalid("the UTF-16 text is not valid"));
    }
    let body = bytes.strip_prefix(&UTF8_BOM).unwrap_or(bytes);
    String::from_utf8(body.to_vec()).map_err(|_| invalid("the file is not UTF-8 or UTF-16 text"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn config_directory() -> io::Result<PathBuf> {
    std::env::var_os("APPDATA")
        .map(|appdata| PathBuf::from(appdata).join("IronRDP").join("mstsc"))
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "the APPDATA folder is not set"))
}

pub(crate) fn default_profile_path() -> io::Result<PathBuf> {
    Ok(config_directory()?.join("Default.rdp"))
}

/// The profile the dialog opens with: the saved default if there is one, otherwise the built-in defaults.
pub(crate) fn load_default() -> io::Result<Loaded> {
    match read_rdp(&default_profile_path()?) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Loaded {
            profile: Profile::default(),
            skipped_lines: 0,
        }),
        other => other,
    }
}

fn recent_path() -> io::Result<PathBuf> {
    Ok(config_directory()?.join("recent.txt"))
}

fn preferences_path() -> io::Result<PathBuf> {
    Ok(config_directory()?.join("preferences.txt"))
}

/// Reads `name` from preference `text`, which holds one `name=value` per line, the last one winning.
fn value_in<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .rev()
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

/// Reads a `name=0` or `name=1` line.
fn flag_in(text: &str, name: &str) -> Option<bool> {
    match value_in(text, name)? {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// Returns `text` with `name` set, replacing an earlier value and keeping every other line.
fn with_value(text: &str, name: &str, value: &str) -> String {
    let mut lines = text
        .lines()
        .filter(|line| {
            line.split_once('=')
                .is_none_or(|(key, _)| !key.trim().eq_ignore_ascii_case(name))
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    lines.push(format!("{name}={value}"));
    lines.join("\n")
}

fn with_flag(text: &str, name: &str, value: bool) -> String {
    with_value(text, name, if value { "1" } else { "0" })
}

fn read_preferences() -> io::Result<String> {
    match std::fs::read_to_string(preferences_path()?) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(String::new()),
        other => other,
    }
}

fn write_preferences(text: &str) -> io::Result<()> {
    let path = preferences_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)
}

/// Reads a setting that only this client keeps, so stock `mstsc` state is never touched.
pub(crate) fn preference_flag(name: &str, default: bool) -> io::Result<bool> {
    Ok(flag_in(&read_preferences()?, name).unwrap_or(default))
}

pub(crate) fn set_preference_flag(name: &str, value: bool) -> io::Result<()> {
    write_preferences(&with_flag(&read_preferences()?, name, value))
}

/// Reads a text setting that only this client keeps.
pub(crate) fn preference_text(name: &str) -> io::Result<Option<String>> {
    Ok(value_in(&read_preferences()?, name).map(str::to_owned))
}

pub(crate) fn set_preference_text(name: &str, value: &str) -> io::Result<()> {
    write_preferences(&with_value(&read_preferences()?, name, value))
}

/// The computers connected to before, newest first.
pub(crate) fn load_recent() -> io::Result<Vec<String>> {
    match std::fs::read_to_string(recent_path()?) {
        Ok(text) => Ok(text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Puts `address` first in the saved list, dropping an earlier spelling of it and the oldest entries beyond the limit.
pub(crate) fn remember(address: &str) -> io::Result<Vec<String>> {
    let mut recent = load_recent()?;
    recent.retain(|entry| !entry.eq_ignore_ascii_case(address));
    recent.insert(0, address.to_owned());
    recent.truncate(RECENT_LIMIT);
    let path = recent_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, recent.join("\n"))?;
    Ok(recent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_file(name: &str) -> PathBuf {
        // Each test owns its directory, because tests run in parallel and remove it when they finish.
        std::env::temp_dir()
            .join(format!("ironrdp-mstsc-test-{}-{name}", std::process::id()))
            .join(name)
    }

    #[test]
    fn written_files_are_utf16_with_a_byte_order_mark_and_read_back() {
        let path = scratch_file("round-trip.rdp");
        let profile = Profile {
            address: "serveur-\u{e9}.example".to_owned(),
            ..Profile::default()
        };
        write_rdp(&path, &profile).expect("write");
        let bytes = std::fs::read(&path).expect("read bytes");
        assert_eq!(bytes[..2], UTF16_LE_BOM);
        let loaded = read_rdp(&path).expect("read");
        assert_eq!(loaded.profile, profile);
        assert_eq!(loaded.skipped_lines, 0);
        drop(std::fs::remove_dir_all(path.parent().expect("parent")));
    }

    #[test]
    fn utf8_files_with_blank_lines_and_bad_lines_are_read_and_counted() {
        let path = scratch_file("utf8.rdp");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(
            &path,
            "\u{feff}full address:s:example.test\r\n\r\nscreen mode id:i:2\r\nnot a property\r\n",
        )
        .expect("write");
        let loaded = read_rdp(&path).expect("read");
        assert_eq!(loaded.profile.address, "example.test");
        assert!(loaded.profile.full_screen);
        assert_eq!(loaded.skipped_lines, 1);
        drop(std::fs::remove_dir_all(path.parent().expect("parent")));
    }

    #[test]
    fn preferences_keep_other_lines_and_the_last_value_wins() {
        let text = with_flag("PinBar=1\nConfirmClose=1", "confirmclose", false);
        assert_eq!(text, "PinBar=1\nconfirmclose=0");
        assert_eq!(flag_in(&text, "ConfirmClose"), Some(false));
        assert_eq!(flag_in(&text, "PinBar"), Some(true));
        assert_eq!(flag_in(&text, "Missing"), None);
        assert_eq!(flag_in("ConfirmClose=maybe", "ConfirmClose"), None);
    }

    #[test]
    fn a_text_preference_replaces_its_old_value_and_leaves_flags_alone() {
        let text = with_value("PinBar=1\nEngine=ironrdp", "Engine", "mstscax");
        assert_eq!(value_in(&text, "engine"), Some("mstscax"));
        assert_eq!(flag_in(&text, "PinBar"), Some(true));
        assert_eq!(value_in(&text, "Missing"), None);
    }

    #[test]
    fn truncated_utf16_is_rejected() {
        assert_eq!(
            decode(&[0xFF, 0xFE, 0x41]).expect_err("odd length").kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn duplicate_preferences_use_the_last_case_insensitive_value() {
        // oracle: mutant reading the first duplicate or comparing preference keys case-sensitively.
        let text = " PinConnectionBar = 1\r\nEngine=ironrdp\r\npinconnectionbar=0\r\n ENGINE = mstscax ";
        assert_eq!(flag_in(text, "PinConnectionBar"), Some(false));
        assert_eq!(value_in(text, "engine"), Some("mstscax"));
        assert_eq!(
            flag_in("pinconnectionbar=0\n PINCONNECTIONBAR = 1 ", "PinConnectionBar"),
            Some(true)
        );
    }

    #[test]
    fn a_missing_or_malformed_final_flag_has_no_boolean_value() {
        // oracle: mutant resurrecting an earlier valid flag when its final value is malformed.
        assert_eq!(flag_in("PinConnectionBar\nOther=1", "PinConnectionBar"), None);
        for (name, value) in [
            ("empty", ""),
            ("blank", " \t "),
            ("word", "true"),
            ("above_binary", "2"),
            ("negative", "-1"),
            ("extra_equals", "1=0"),
        ] {
            let text = format!("PinConnectionBar=1\npinconnectionbar={value}");
            assert_eq!(flag_in(&text, "PinConnectionBar"), None, "{name}");
        }
    }

    #[test]
    fn flag_updates_round_trip_and_are_idempotent_with_duplicates() {
        // oracle: property round-trip.
        // oracle: property idempotent.
        let text = "PinConnectionBar=0\npinconnectionbar=1\nEngine=mstscax";
        for (name, value) in [("unpinned", false), ("pinned", true)] {
            let updated = with_flag(text, "PinConnectionBar", value);

            assert_eq!(flag_in(&updated, "pinconnectionbar"), Some(value), "{name}");
            assert_eq!(value_in(&updated, "Engine"), Some("mstscax"), "{name}");
            assert_eq!(with_flag(&updated, "PinConnectionBar", value), updated, "{name}");
        }
    }

    #[test]
    fn text_updates_round_trip_empty_and_equals_values() {
        // oracle: property round-trip.
        // oracle: property idempotent.
        let text = "Engine=ironrdp\nENGINE=mstscax\nPinConnectionBar=1";
        for (name, value) in [("empty", ""), ("plain", "ironrdp"), ("equals", "custom=value=more")] {
            let updated = with_value(text, "Engine", value);

            assert_eq!(value_in(&updated, "engine"), Some(value), "{name}");
            assert_eq!(flag_in(&updated, "PinConnectionBar"), Some(true), "{name}");
            assert_eq!(with_value(&updated, "Engine", value), updated, "{name}");
        }
    }
}
