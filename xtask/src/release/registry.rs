//! Reads which versions of a crate crates.io holds, from its [sparse index].
//!
//! [sparse index]: https://doc.rust-lang.org/cargo/reference/registry-index.html#sparse-protocol

use std::collections::{BTreeMap, BTreeSet};

use tinyjson::JsonValue;

use super::Version;
use crate::prelude::*;

/// Returns the versions of `name` on crates.io, yanked ones included since they cannot be published again.
///
/// A crate crates.io does not know has no versions.
pub(super) fn published_versions(sh: &Shell, name: &str) -> anyhow::Result<BTreeSet<Version>> {
    let url = format!("https://index.crates.io/{}", index_path(name));
    let write_out = "\n%{http_code}";
    let output = cmd!(
        sh,
        "curl --silent --show-error --location --retry 3 --write-out {write_out} {url}"
    )
    .ignore_status()
    .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (entries, status) = text.rsplit_once('\n').unwrap_or(("", &text));

    match status.trim() {
        "200" => Ok(parse_index(entries)),
        "404" => Ok(BTreeSet::new()),
        status => anyhow::bail!("crates.io index answered `{status}` for `{name}`"),
    }
}

/// Returns the latest version on crates.io of each named crate that crates.io holds.
pub(super) fn latest_versions(sh: &Shell, names: &[&str]) -> anyhow::Result<BTreeMap<String, Version>> {
    let mut latest = BTreeMap::new();

    for &name in names {
        if let Some(version) = published_versions(sh, name)?.last() {
            latest.insert(name.to_owned(), *version);
        }
    }

    Ok(latest)
}

/// Parses an index file, one JSON object per published version.
fn parse_index(entries: &str) -> BTreeSet<Version> {
    entries
        .lines()
        .filter_map(|line| {
            let entry: JsonValue = line.parse().ok()?;
            let version: &String = entry["vers"].get()?;
            Version::parse(version)
        })
        .collect()
}

/// The path of a crate's file in a registry index, as described in [Index files].
///
/// [Index files]: https://doc.rust-lang.org/cargo/reference/registry-index.html#index-files
#[expect(
    clippy::string_slice,
    reason = "crate names are ASCII, so every index is a character boundary"
)]
fn index_path(name: &str) -> String {
    let name = name.to_ascii_lowercase();

    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: spec Cargo Book, Registry Index §Index files
    #[test]
    fn index_paths() {
        assert_eq!(index_path("a"), "1/a");
        assert_eq!(index_path("ab"), "2/ab");
        assert_eq!(index_path("abc"), "3/a/abc");
        assert_eq!(index_path("ironrdp-svc"), "ir/on/ironrdp-svc");
        assert_eq!(index_path("Cargo"), "ca/rg/cargo");
    }

    // oracle: spec Cargo Book, Registry Index §JSON schema, one object per line with the version in `vers`
    #[test]
    fn index_entries_give_their_versions() {
        let entries = concat!(
            r#"{"name":"ironrdp-svc","vers":"0.9.0","deps":[],"cksum":"a","features":{},"yanked":false}"#,
            "\n",
            r#"{"name":"ironrdp-svc","vers":"0.10.0","deps":[],"cksum":"b","features":{},"yanked":true}"#,
            "\n",
        );

        assert_eq!(
            parse_index(entries),
            BTreeSet::from([
                Version::parse("0.9.0").expect("valid version"),
                Version::parse("0.10.0").expect("valid version")
            ])
        );
    }
}
