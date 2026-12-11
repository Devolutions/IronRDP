//! Publishes the crates of a merged release PR, then tags each published version and creates the GitHub Releases.
//!
//! The two are separate commands so that the token that pushes tags and creates GitHub Releases is never in the
//! environment of `cargo publish`, which runs the build scripts of the published crates and their dependencies.

use std::collections::BTreeSet;

use super::{Package, ReleaseState, Status, changelog};
use crate::prelude::*;

/// The releasable crates whose current version is at or after their latest tag, dependencies first.
fn current_releases<'a>(state: &ReleaseState<'a>) -> Vec<&'a Package> {
    state
        .order
        .iter()
        .copied()
        .filter(|package| match state.statuses.get(package.name.as_str()) {
            Some(Status::Releasable { last }) => *last <= package.version,
            Some(Status::Held { reason }) => {
                println!("Hold `{}`: {reason}", package.name);
                false
            }
            None => false,
        })
        .collect()
}

fn is_published(state: &ReleaseState<'_>, package: &Package) -> bool {
    state
        .published
        .get(&package.name)
        .is_some_and(|versions| versions.contains(&package.version))
}

/// Fails unless `HEAD` is a release commit: a branch of `origin/master` that merges nothing back from it
/// and changes only manifests, lockfiles and changelogs.
///
/// Code that reaches the branch otherwise was neither semver-checked nor described in a changelog.
fn ensure_release_commit(sh: &Shell) -> anyhow::Result<()> {
    let base = cmd!(sh, "git merge-base HEAD origin/master").read()?;
    let merges = cmd!(sh, "git rev-list --merges {base}..HEAD").read()?;

    anyhow::ensure!(
        merges.trim().is_empty(),
        "the release branch merges other commits; publish from the commit `cargo xtask release prepare` wrote"
    );

    let changed = cmd!(sh, "git diff --name-only {base} HEAD").read()?;
    let others: Vec<&str> = changed.lines().filter(|path| !is_release_file(path)).collect();

    anyhow::ensure!(
        others.is_empty(),
        "the release branch changes more than versions and changelogs, land these on master first: {}",
        others.join(", ")
    );

    Ok(())
}

/// Whether a release may change the file at `path`, relative to the repository root.
fn is_release_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);

    matches!(name, "Cargo.toml" | "Cargo.lock" | "CHANGELOG.md")
}

/// Publishes every releasable crate whose version is not on crates.io yet, dependencies first.
///
/// A version already on crates.io is skipped, so a failed run can be re-run from the same commit.
/// `CARGO_REGISTRY_TOKEN` authenticates `cargo publish`.
pub fn publish(sh: &Shell, dry_run: bool) -> anyhow::Result<()> {
    let _s = Section::new("RELEASE-PUBLISH");

    ensure_release_commit(sh)?;
    let packages = super::workspace_packages(sh)?;
    let state = super::release_state(sh, &packages)?;
    let to_publish: Vec<&Package> = current_releases(&state)
        .into_iter()
        .filter(|package| !is_published(&state, package))
        .collect();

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

    Ok(())
}

/// Tags at `HEAD` every releasable version that is on crates.io but has no tag on `origin`, and creates the missing GitHub Releases.
///
/// Each step is done only when missing, so a failed run can be re-run from the same commit.
/// Git and `gh` authenticate with `GH_TOKEN`; the GitHub Releases it creates trigger release-binaries.yml.
pub fn tag(sh: &Shell, dry_run: bool) -> anyhow::Result<()> {
    let _s = Section::new("RELEASE-TAG");

    ensure_release_commit(sh)?;
    let packages = super::workspace_packages(sh)?;
    let state = super::release_state(sh, &packages)?;
    let pushed_tags = remote_tags(sh)?;

    for package in current_releases(&state) {
        let tag = package.tag(package.version);

        if !is_published(&state, package) {
            println!("Skip `{}` {}, not on crates.io", package.name, package.version);
            continue;
        }

        if !pushed_tags.contains(&tag) {
            println!("Tag {tag}");

            if !dry_run {
                // A tag left by an earlier run whose push failed is replaced.
                cmd!(sh, "git tag --force {tag} HEAD").run()?;
                cmd!(sh, "git push origin refs/tags/{tag}").run()?;
            }
        }

        if package.settings.github_release && !dry_run {
            github_release(sh, package, &tag)?;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: reference .github/skills/release-crates/SKILL.md, where a release commit changes only versions, requirements, lockfiles and changelogs
    #[test]
    fn only_versions_and_changelogs_are_release_files() {
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "fuzz/Cargo.lock",
            "crates/ironrdp-pdu/Cargo.toml",
            "crates/ironrdp-pdu/CHANGELOG.md",
        ] {
            assert!(is_release_file(path), "{path}");
        }

        for path in [
            "crates/ironrdp-pdu/src/lib.rs",
            "crates/ironrdp-pdu/README.md",
            ".github/workflows/release-crates.yml",
        ] {
            assert!(!is_release_file(path), "{path}");
        }
    }

    // oracle: spec git-ls-remote(1), whose annotated tags also appear peeled with a `^{}` suffix
    #[test]
    fn remote_tags_are_listed_once() {
        let output = "1111\trefs/tags/ironrdp-svc-v0.10.0\n2222\trefs/tags/ironrdp-pdu-v0.11.0\n3333\trefs/tags/ironrdp-pdu-v0.11.0^{}\n";

        assert_eq!(
            parse_remote_tags(output),
            BTreeSet::from(["ironrdp-pdu-v0.11.0".to_owned(), "ironrdp-svc-v0.10.0".to_owned()])
        );
    }
}
