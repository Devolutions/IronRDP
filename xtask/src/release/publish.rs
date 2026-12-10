//! Publishes the crates of a merged release PR, tags each version and creates the GitHub Releases.

use std::collections::BTreeSet;

use super::{Package, Status, changelog};
use crate::prelude::*;

/// Publishes every releasable crate whose version has no tag on `origin` yet, dependencies first.
///
/// Publishing, tagging and the GitHub Release are each done only when missing, so a failed run can be re-run from the same commit:
/// a version already on crates.io is only tagged, and a tagged version still gets its missing GitHub Release.
/// `CARGO_REGISTRY_TOKEN` authenticates `cargo publish`, and `GH_TOKEN` creates the GitHub Releases.
pub fn publish(sh: &Shell, dry_run: bool) -> anyhow::Result<()> {
    let _s = Section::new("RELEASE-PUBLISH");

    let packages = super::workspace_packages(sh)?;
    let workspace_names: BTreeSet<&str> = packages.iter().map(|package| package.name.as_str()).collect();
    let tags = super::released_versions(sh, &workspace_names)?;
    let pushed_tags = remote_tags(sh)?;
    let order = super::topological_order(&packages);
    let statuses = super::statuses(&order, &tags);

    let mut to_publish: Vec<&Package> = Vec::new();
    let mut to_release: Vec<&Package> = Vec::new();

    for package in &order {
        match statuses.get(package.name.as_str()) {
            Some(Status::Releasable { last }) if *last <= package.version => {
                if !pushed_tags.contains(&package.tag(package.version)) {
                    to_publish.push(package);
                } else if package.settings.github_release {
                    to_release.push(package);
                }
            }
            Some(Status::Held { reason }) => println!("Hold `{}`: {reason}", package.name),
            _ => {}
        }
    }

    for package in &to_publish {
        println!("Publish `{}` {}", package.name, package.version);
    }

    if dry_run {
        if !to_publish.is_empty() {
            // Packaging them together resolves their requirements on one another before any of them is on crates.io.
            let package_args: Vec<String> = to_publish
                .iter()
                .flat_map(|package| ["--package".to_owned(), package.name.clone()])
                .collect();
            cmd!(sh, "{CARGO} package --no-verify {package_args...}").run()?;
        }

        return Ok(());
    }

    for package in &to_publish {
        let name = &package.name;
        let version = package.version.to_string();
        let tag = package.tag(package.version);

        if is_on_crates_io(sh, name, &version)? {
            println!("`{name}` {version} is already on crates.io");
        } else {
            let features = package.settings.publish_features.join(",");
            let mut args = Vec::new();

            if !features.is_empty() {
                args.extend(["--features".to_owned(), features]);
            }

            if package.settings.no_verify {
                args.push("--no-verify".to_owned());
            }

            cmd!(sh, "{CARGO} publish --package {name} {args...}").run()?;
        }

        // A tag left by an earlier run whose push failed is replaced.
        cmd!(sh, "git tag --force {tag} HEAD").run()?;
        cmd!(sh, "git push origin refs/tags/{tag}").run()?;

        if package.settings.github_release {
            github_release(sh, package, &tag)?;
        }
    }

    for package in &to_release {
        github_release(sh, package, &package.tag(package.version))?;
    }

    Ok(())
}

/// Returns the tags on `origin`, where a tag pushed by an earlier run is, whether or not this clone has it.
fn remote_tags(sh: &Shell) -> anyhow::Result<BTreeSet<String>> {
    let output = cmd!(sh, "git ls-remote --tags origin").read()?;

    Ok(parse_remote_tags(&output))
}

/// Parses `git ls-remote --tags` output, keeping each tag name once.
fn parse_remote_tags(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .filter_map(|line| line.split_once("refs/tags/"))
        .map(|(_, tag)| tag.trim_end_matches("^{}").to_owned())
        .collect()
}

/// Creates the GitHub Release of a tag, with the changelog section of its version as notes.
fn github_release(sh: &Shell, package: &Package, tag: &str) -> anyhow::Result<()> {
    if cmd!(sh, "gh release view {tag}")
        .quiet()
        .ignore_stdout()
        .ignore_stderr()
        .run()
        .is_ok()
    {
        println!("The GitHub Release of {tag} already exists");
        return Ok(());
    }

    let changelog = sh.read_file(package.changelog_path())?;
    let notes = changelog::section(&changelog, package.version).with_context(|| {
        format!(
            "find the {} section of the `{}` changelog",
            package.version, package.name
        )
    })?;
    let notes_path = std::env::temp_dir().join(format!("{tag}-notes.md"));
    sh.write_file(&notes_path, notes)?;

    cmd!(
        sh,
        "gh release create {tag} --verify-tag --title {tag} --notes-file {notes_path}"
    )
    .run()?;

    Ok(())
}

/// Whether crates.io lists `version` of `name`, read from its [sparse index].
///
/// [sparse index]: https://doc.rust-lang.org/cargo/reference/registry-index.html#index-files
fn is_on_crates_io(sh: &Shell, name: &str, version: &str) -> anyhow::Result<bool> {
    let url = format!("https://index.crates.io/{}", index_path(name));
    let write_out = "%{http_code}";
    let output = cmd!(
        sh,
        "curl --silent --show-error --location --write-out {write_out} {url}"
    )
    .ignore_status()
    .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (entries, status) = text.split_at(text.len().saturating_sub(3));

    match status {
        "200" => Ok(entries
            .lines()
            .any(|line| line.contains(&format!("\"vers\":\"{version}\"")))),
        "404" => Ok(false),
        _ => anyhow::bail!("crates.io index answered {status} for `{name}`"),
    }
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

    // oracle: spec git-ls-remote(1), whose annotated tags also appear peeled with a `^{}` suffix
    #[test]
    fn remote_tags_are_listed_once() {
        let output = "1111\trefs/tags/ironrdp-svc-v0.10.0\n2222\trefs/tags/ironrdp-pdu-v0.11.0\n3333\trefs/tags/ironrdp-pdu-v0.11.0^{}\n";

        assert_eq!(
            parse_remote_tags(output),
            BTreeSet::from(["ironrdp-pdu-v0.11.0".to_owned(), "ironrdp-svc-v0.10.0".to_owned()])
        );
    }

    // oracle: spec Cargo Book, Registry Index §Index files
    #[test]
    fn index_paths() {
        assert_eq!(index_path("a"), "1/a");
        assert_eq!(index_path("ab"), "2/ab");
        assert_eq!(index_path("abc"), "3/a/abc");
        assert_eq!(index_path("ironrdp-svc"), "ir/on/ironrdp-svc");
        assert_eq!(index_path("Cargo"), "ca/rg/cargo");
    }
}
