//! Prepares a release: chooses the crates to release and their versions, then writes manifests, lockfiles and changelogs.
//!
//! A crate changed since its last release gets a patch release, raised by cargo-semver-checks or `--breaking`,
//! and git-cliff drafts its changelog section from the commits that changed it.

use core::fmt::Write as _;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{
    Change, Package, Precision, Release, Status, Version, changelog, inherited, plan, public_dependencies,
    requirement_accepts,
};
use crate::prelude::*;

pub struct PrepareOptions {
    /// Where to write the release PR description.
    pub pr_body: Option<PathBuf>,
    /// Whether cargo-semver-checks raises the versions of releases that break the API.
    pub semver_checks: bool,
    /// Crates to give a breaking release, for a break cargo-semver-checks cannot see, such as a behavior change.
    pub breaking: Vec<String>,
}

/// A crate in the release being prepared.
struct Planned {
    last: Version,
    next: Version,
    reasons: Vec<String>,
    /// Workspace dependencies whose release this crate's requirement no longer accepts.
    dependency_updates: BTreeSet<String>,
    /// Changelog entries for the workspace values the crate inherits that changed since its last release.
    inherited_updates: Vec<String>,
}

/// What cargo-semver-checks found for the crates it checked.
#[derive(Default)]
struct SemverReport {
    /// One line per crate checked.
    checked: Vec<String>,
    /// The crates whose check could not run, with the error, whose versions reviewers confirm by hand.
    unchecked: Vec<(String, String)>,
}

impl Planned {
    fn is_breaking(&self) -> bool {
        self.last.is_incompatible_with(self.next)
    }
}

pub fn prepare(sh: &Shell, options: &PrepareOptions) -> anyhow::Result<()> {
    let _s = Section::new("RELEASE-PREPARE");

    if !is_installed(sh, "git-cliff") || (options.semver_checks && !is_installed(sh, "cargo-semver-checks")) {
        anyhow::bail!("release tools are missing, run `cargo xtask release install`");
    }

    let packages = super::workspace_packages(sh)?;
    let state = super::release_state(sh, &packages)?;
    let (order, statuses) = (&state.order, &state.statuses);
    let root_now: toml::Table = sh.read_file("Cargo.toml")?.parse().context("parse Cargo.toml")?;
    let by_name: BTreeMap<&str, &Package> = packages
        .iter()
        .map(|package| (package.name.as_str(), package))
        .collect();
    // Manifests do not change until `apply`, so the public dependencies of every releasable crate are read once,
    // including crates that only a dependency's release will pull in.
    let mut public_deps = BTreeMap::new();

    let mut planned: BTreeMap<String, Planned> = BTreeMap::new();
    let mut awaiting = Vec::new();

    for name in &options.breaking {
        anyhow::ensure!(
            matches!(statuses.get(name.as_str()), Some(Status::Releasable { .. })),
            "`{name}` is not a releasable crate"
        );
    }

    for package in order {
        let Some(&Status::Releasable { last }) = statuses.get(package.name.as_str()) else {
            continue;
        };

        anyhow::ensure!(
            last <= package.version,
            "`{}` is at {}, behind its latest tag {last}",
            package.name,
            package.version
        );

        // A version on crates.io past the latest tag was published by a release whose tagging has not completed.
        if last < package.version && state.is_published(package) {
            awaiting.push(format!("`{}` {}", package.name, package.version));
            continue;
        }

        let tag = package.tag(last);
        let commits = commits_since(sh, &tag, package.dir())?;

        let root_then: toml::Table = cmd!(sh, "git show {tag}:Cargo.toml")
            .read()?
            .parse()
            .with_context(|| format!("parse Cargo.toml at {tag}"))?;
        let manifest_text = sh.read_file(&package.manifest_path)?;
        public_deps.insert(package.name.as_str(), public_dependencies(&manifest_text));
        let manifest: toml::Table = manifest_text
            .parse()
            .with_context(|| format!("parse the manifest of `{}`", package.name))?;
        let inherited_updates = inherited::changes(&root_then, &root_now, &manifest);

        let is_marked_breaking = options.breaking.contains(&package.name);

        if commits == 0 && inherited_updates.is_empty() && last == package.version && !is_marked_breaking {
            continue;
        }

        let mut change = Change::Patch;
        let mut reasons = Vec::new();

        if commits != 0 {
            reasons.push(format!("{commits} commit(s) since {last}"));
        }

        if is_marked_breaking {
            change = Change::Breaking;
            reasons.push("marked breaking".to_owned());
        }

        if last < package.version {
            // Such as a version prepared while the crate was held: it never shipped, so the new release replaces its changelog section.
            reasons.push(format!("unpublished {} prepared earlier", package.version));
        }

        if !inherited_updates.is_empty() {
            reasons.push("inherited workspace values changed".to_owned());
        }

        planned.insert(
            package.name.clone(),
            Planned {
                last,
                next: last.bumped(change).max(package.version),
                reasons,
                dependency_updates: BTreeSet::new(),
                inherited_updates,
            },
        );
    }

    // Releasing on top of them would plan their versions again, or move their requirements away from what crates.io holds.
    anyhow::ensure!(
        awaiting.is_empty(),
        "published versions have no release tag yet, re-run the `Release crates` workflow on the release branch that published them: {}",
        awaiting.join(", ")
    );

    // Every non-breaking release is checked, including those that only follow a dependency,
    // and a raised version can pull in more dependants.
    let mut semver = SemverReport::default();
    let mut checked = BTreeSet::new();

    loop {
        propagate(order, statuses, &public_deps, &mut planned)?;

        if !options.semver_checks {
            break;
        }

        let to_check: Vec<String> = planned
            .iter()
            .filter(|(name, plan)| !plan.is_breaking() && !checked.contains(*name))
            .map(|(name, _)| name.clone())
            .collect();

        if to_check.is_empty() {
            break;
        }

        semver_checks(sh, &by_name, &mut planned, &to_check, &mut semver);
        checked.extend(to_check);
    }

    if planned.is_empty() {
        println!("No crate needs a release");
    } else {
        apply(sh, &packages, &by_name, &public_deps, &planned)?;
    }

    if let Some(path) = &options.pr_body {
        let body = pr_body(order, statuses, &planned, &semver);
        sh.write_file(path, body)?;
    }

    Ok(())
}

/// Raises the versions that cargo-semver-checks finds too small for the named crates.
///
/// A crate whose check cannot run keeps the version its commits call for and is reported as unchecked,
/// so that reviewers confirm it before merging.
fn semver_checks(
    sh: &Shell,
    by_name: &BTreeMap<&str, &Package>,
    planned: &mut BTreeMap<String, Planned>,
    names: &[String],
    report: &mut SemverReport,
) {
    for name in names {
        let Some(plan) = planned.get_mut(name) else {
            continue;
        };
        let package = by_name[name.as_str()];
        let last = plan.last.to_string();
        let features = package.settings.publish_features.join(",");
        // The default heuristic enables every feature, which a crate with mutually exclusive features does not build with.
        let feature_args: &[&str] = if features.is_empty() {
            &[]
        } else {
            &["--default-features", "--features", &features]
        };

        let output = cmd!(
            sh,
            "{CARGO} semver-checks check-release --package {name} --baseline-version {last} --release-type patch {feature_args...}"
        )
        .ignore_status()
        .output();

        let outcome = match output {
            Ok(output) if output.status.success() => Ok((0, 0)),
            Ok(output) => {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                failed_checks(&text).ok_or_else(|| {
                    text.lines()
                        .find(|line| line.trim_start().starts_with("error"))
                        .map_or_else(|| "the check did not run".to_owned(), |line| line.trim().to_owned())
                })
            }
            Err(error) => Err(error.to_string()),
        };

        let line = match outcome {
            Ok((0, 0)) => format!("Checked `{name}`: no semver update required"),
            Ok((major, minor)) => {
                let change = if 0 < major { Change::Breaking } else { Change::Feature };
                let raised = plan.last.bumped(change).max(plan.next);

                if raised != plan.next {
                    plan.reasons.push("semver-checks".to_owned());
                    plan.next = raised;
                }

                format!("Checked `{name}`: {major} major and {minor} minor check(s) failed, at least {raised}")
            }
            Err(error) => {
                if std::env::var_os("GITHUB_ACTIONS").is_some() {
                    println!("::warning::Could not semver-check `{name}`: {error}");
                } else {
                    println!("Could not semver-check `{name}`: {error}");
                }

                report.unchecked.push((name.clone(), error));
                continue;
            }
        };

        println!("{line}");
        report.checked.push(line);
    }
}

/// Reads the failed major and minor check counts from the summary cargo-semver-checks prints.
fn failed_checks(output: &str) -> Option<(u32, u32)> {
    let summary = output.lines().find(|line| line.contains("checks failed"))?;
    // The counts follow the colon, as in `Summary semver requires new major version: 2 major and 1 minor checks failed`.
    let (_, summary) = summary.rsplit_once(':')?;
    let count = |kind: &str| -> Option<u32> {
        let before = summary.split_once(&format!(" {kind}"))?.0;
        before.rsplit(|ch: char| !ch.is_ascii_digit()).next()?.parse().ok()
    };

    Some((count("major")?, count("minor")?))
}

/// Releases the crates whose requirement on a released workspace crate no longer accepts it,
/// and gives a breaking release to crates whose public dependencies take one, until neither adds anything.
fn propagate(
    order: &[&Package],
    statuses: &BTreeMap<&str, Status>,
    public_deps: &BTreeMap<&str, BTreeSet<String>>,
    planned: &mut BTreeMap<String, Planned>,
) -> anyhow::Result<()> {
    loop {
        let mut changed = false;

        for package in order {
            let Some(&Status::Releasable { last }) = statuses.get(package.name.as_str()) else {
                continue;
            };

            for dep in &package.deps {
                let Some(next) = planned.get(&dep.name).map(|plan| plan.next) else {
                    continue;
                };

                if requirement_accepts(&dep.requirement, next) != Some(false) {
                    continue;
                }

                let plan = planned.entry(package.name.clone()).or_insert_with(|| {
                    changed = true;
                    Planned {
                        last,
                        next: last.bumped(Change::Patch).max(package.version),
                        reasons: Vec::new(),
                        dependency_updates: BTreeSet::new(),
                        inherited_updates: Vec::new(),
                    }
                });

                if plan.dependency_updates.insert(dep.name.clone()) {
                    plan.reasons.push(format!("requires `{}` {next}", dep.name));
                    changed = true;
                }
            }
        }

        let releases: Vec<Release> = planned
            .iter()
            .map(|(name, plan)| Release {
                name: name.clone(),
                previous: plan.last,
                current: plan.next,
                public_deps: public_deps.get(name.as_str()).cloned().unwrap_or_default(),
            })
            .collect();

        for bump in plan(&releases) {
            let plan = planned.get_mut(&bump.name).context("bumped crate is not planned")?;
            plan.next = bump.required;
            plan.reasons
                .push(format!("public dependencies {} break", bump.because_of.join(", ")));
            changed = true;
        }

        if !changed {
            return Ok(());
        }
    }
}

fn apply(
    sh: &Shell,
    packages: &[Package],
    by_name: &BTreeMap<&str, &Package>,
    public_deps: &BTreeMap<&str, BTreeSet<String>>,
    planned: &BTreeMap<String, Planned>,
) -> anyhow::Result<()> {
    let cliff: toml::Table = sh.read_file("cliff.toml")?.parse().context("parse cliff.toml")?;
    let changelog_header = cliff
        .get("changelog")
        .and_then(|changelog| changelog.get("header"))
        .and_then(toml::Value::as_str)
        .context("cliff.toml has no changelog header")?;

    for (name, plan) in planned {
        let package = by_name[name.as_str()];
        let mut manifest = sh.read_file(&package.manifest_path)?;

        if package.version != plan.next {
            manifest = super::set_package_version(&manifest, package.version, plan.next)
                .with_context(|| format!("find the package version of `{name}`"))?;
        }

        let manifest = require_unreleased_versions(&manifest, package, by_name, planned);
        sh.write_file(&package.manifest_path, manifest)?;

        let public = public_deps
            .get(name.as_str())
            .context("planned crate has no public dependencies recorded")?;
        let entries: Vec<String> = plan
            .dependency_updates
            .iter()
            .map(|dep| {
                let dep_plan = &planned[dep];
                let is_public = public.contains(dep);
                let breaking = if is_public && dep_plan.is_breaking() && plan.is_breaking() {
                    "[**breaking**] "
                } else {
                    ""
                };
                let public = if is_public { "public " } else { "" };

                format!(
                    "{breaking}Update `{dep}` {public}dependency to {}",
                    requirement_display(dep_plan.next)
                )
            })
            .chain(plan.inherited_updates.iter().cloned())
            .collect();

        let section = changelog::render(sh, package, plan.last, plan.next)?;
        let section = changelog::add_build_entries(&section, &entries);
        let changelog_path = package.changelog_path();
        let existing = if sh.path_exists(&changelog_path) {
            let changelog = sh.read_file(&changelog_path)?;

            // The new section covers every change since the last release, including those of an unpublished version.
            Some(if plan.last < package.version {
                changelog::remove_section(&changelog, package.version)
            } else {
                changelog
            })
        } else {
            None
        };

        sh.write_file(
            &changelog_path,
            changelog::insert(existing.as_deref(), changelog_header, &section),
        )?;
    }

    let versions: Vec<(&str, Version)> = planned.iter().map(|(name, plan)| (name.as_str(), plan.next)).collect();
    // A released crate may use what only the new version of a dependency released with it has,
    // so its requirements take the full versions, which `"0.10"` would not when `0.10.1` is released.
    let released: BTreeSet<&str> = planned.keys().map(String::as_str).collect();
    // A release also takes the latest compatible third-party dependencies.
    super::set_requirements(sh, packages, &versions, &released, &[])
}

/// Rewrites a released crate's requirements on the workspace crates left out of the release to their full current versions.
///
/// A crate left out of the release is at its latest release, the code the released crate was built against.
/// A shorter requirement, such as `"0.10"` while `0.10.1` is the latest release, would also accept earlier releases,
/// which may lack what the released crate uses.
/// Requirements on crates released with it are left to [`super::set_requirements`],
/// and dev-only dependencies keep theirs, since dependants never build them.
fn require_unreleased_versions(
    manifest: &str,
    package: &Package,
    by_name: &BTreeMap<&str, &Package>,
    planned: &BTreeMap<String, Planned>,
) -> String {
    // UNTESTED: a crate left out of the release has the version of its latest release,
    // because `prepare` plans every crate whose version differs from its latest tag or that changed since.
    // Otherwise the requirement would name a version crates.io does not hold, and the released crate would not publish.
    // When changing which crates `prepare` leaves out, check that the current version of each one is still on crates.io.
    package
        .deps
        .iter()
        .filter(|dep| !planned.contains_key(&dep.name))
        .fold(manifest.to_owned(), |manifest, dep| {
            let version = by_name[dep.name.as_str()].version;
            super::set_requirement(&manifest, &dep.name, version, Precision::Full)
        })
}

/// Writes a version as a changelog names a dependency requirement: the components a caret requirement needs.
fn requirement_display(version: Version) -> String {
    match version {
        Version { major: 0, minor: 0, .. } => version.to_string(),
        Version { major: 0, minor, .. } => format!("0.{minor}"),
        Version { major, minor, .. } => format!("{major}.{minor}"),
    }
}

fn pr_body(
    order: &[&Package],
    statuses: &BTreeMap<&str, Status>,
    planned: &BTreeMap<String, Planned>,
    semver: &SemverReport,
) -> String {
    let mut body = String::new();

    if planned.is_empty() {
        body.push_str("No crate needs a release.\n");
    } else {
        body.push_str("## Crates to publish\n\n| Crate | Version | Why |\n| --- | --- | --- |\n");

        for package in order {
            if let Some(plan) = planned.get(&package.name) {
                let breaking = if plan.is_breaking() { " (breaking)" } else { "" };
                let _ = writeln!(
                    body,
                    "| `{}` | {} → {}{breaking} | {} |",
                    package.name,
                    plan.last,
                    plan.next,
                    plan.reasons.join("; ")
                );
            }
        }
    }

    // A crate that ends up with a breaking release needs no check.
    let unchecked: Vec<String> = semver
        .unchecked
        .iter()
        .filter_map(|(name, error)| {
            let plan = planned.get(name).filter(|plan| !plan.is_breaking())?;
            Some(format!("`{name}` {}: {error}", plan.next))
        })
        .collect();

    if !unchecked.is_empty() {
        body.push_str(
            "\n## Not semver-checked\n\ncargo-semver-checks could not run for these crates. \
             Confirm by hand that each version is large enough before merging, since an undetected breaking change would ship in it:\n\n",
        );

        for result in &unchecked {
            let _ = writeln!(body, "- {result}");
        }
    }

    if !semver.checked.is_empty() {
        body.push_str("\n## Semver checks\n\n");

        for result in &semver.checked {
            let _ = writeln!(body, "- {result}");
        }
    }

    let held: Vec<String> = order
        .iter()
        .filter_map(|package| match statuses.get(package.name.as_str()) {
            Some(Status::Held { reason }) => Some(format!("- `{}`: {reason}", package.name)),
            _ => None,
        })
        .collect();

    if !held.is_empty() {
        body.push_str("\n## Held back\n\n");
        body.push_str(&held.join("\n"));
        body.push('\n');
    }

    body
}

/// Matches the subject of the commit a release PR lands as, which `cliff.toml` also skips.
///
/// A basic regular expression, as `git rev-list --grep` takes it, where parentheses match themselves.
const RELEASE_COMMIT_PATTERN: &str = "^chore(release): prepare for";

/// Counts the commits that touch `dir` since `tag`, other than release commits.
///
/// A release tag points at the head of its release branch, which GitHub squash-merges,
/// so the release commit on `master` is not the tagged one and comes after the tag without being a change.
fn commits_since(sh: &Shell, tag: &str, dir: &Path) -> anyhow::Result<usize> {
    let range = format!("{tag}..HEAD");
    // Git takes forward slashes in pathspecs on every platform.
    let dir = dir.to_string_lossy().replace('\\', "/");
    let grep = format!("--grep={RELEASE_COMMIT_PATTERN}");
    let count = cmd!(sh, "git rev-list --count --invert-grep {grep} {range} -- {dir}").read()?;

    count.trim().parse().context("count the commits of a crate")
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    // oracle: reference cargo-semver-checks 0.51.0 summary lines, the minor one from checking ironrdp-pdu against 0.11.0
    #[rstest]
    #[case::major(
        "     Summary semver requires new major version: 2 major and 1 minor checks failed",
        (2, 1)
    )]
    #[case::minor(
        "     Summary semver requires new minor version: 0 major and 1 minor checks failed",
        (0, 1)
    )]
    fn failed_check_counts_are_read_from_the_summary(#[case] summary: &str, #[case] expected: (u32, u32)) {
        let output = format!("     Checked [   0.126s] 229 checks: 228 pass, 1 fail, 0 warn, 31 skip\n\n{summary}\n");

        assert_eq!(failed_checks(&output), Some(expected));
    }

    // oracle: mutant treating output without a summary, such as a build failure, as passing
    #[test]
    fn output_without_a_summary_has_no_counts() {
        assert_eq!(failed_checks("error: could not compile `ironrdp-tls`"), None);
    }

    fn package(name: &str, deps: &[(&str, &str)]) -> Package {
        Package {
            name: name.to_owned(),
            version: v("0.1.0"),
            manifest_path: format!("crates/{name}/Cargo.toml").into(),
            publish: true,
            deps: deps
                .iter()
                .map(|(dep, requirement)| super::super::Dependency {
                    name: (*dep).to_owned(),
                    requirement: (*requirement).to_owned(),
                })
                .collect(),
            dev_deps: Vec::new(),
            settings: super::super::Settings::default(),
        }
    }

    fn v(value: &str) -> Version {
        Version::parse(value).expect("valid version")
    }

    // oracle: spec Cargo Book, Specifying Dependencies, whose requirements decide which dependants must move,
    // and .agents/skills/public-dependency/SKILL.md, where a public dependency's breaking release breaks its consumer
    #[test]
    fn dependants_follow_the_releases_their_requirements_reject() {
        let packages = [
            package("ironrdp-pdu", &[]),
            package("ironrdp-svc", &[("ironrdp-pdu", "^0.1")]),
            package("ironrdp-session", &[("ironrdp-svc", "^0.1")]),
            package("ironrdp-cliprdr", &[("ironrdp-pdu", ">=0.1")]),
            package("ironrdp-held", &[("ironrdp-pdu", "^0.1")]),
        ];
        let order: Vec<&Package> = packages.iter().collect();
        let statuses: BTreeMap<&str, Status> = packages
            .iter()
            .map(|package| {
                let status = if package.name == "ironrdp-held" {
                    Status::Held {
                        reason: "held".to_owned(),
                    }
                } else {
                    Status::Releasable { last: v("0.1.0") }
                };
                (package.name.as_str(), status)
            })
            .collect();
        let public_deps = BTreeMap::from([("ironrdp-svc", BTreeSet::from(["ironrdp-pdu".to_owned()]))]);
        let mut planned = BTreeMap::from([(
            "ironrdp-pdu".to_owned(),
            Planned {
                last: v("0.1.0"),
                next: v("0.2.0"),
                reasons: Vec::new(),
                dependency_updates: BTreeSet::new(),
                inherited_updates: Vec::new(),
            },
        )]);

        propagate(&order, &statuses, &public_deps, &mut planned).expect("propagation succeeds");

        let next: BTreeMap<&str, String> = planned
            .iter()
            .map(|(name, plan)| (name.as_str(), plan.next.to_string()))
            .collect();
        // The public dependency's break breaks `svc`, whose new version `session` then no longer accepts;
        // `cliprdr` accepts the new `pdu`, and a held crate is never released.
        assert_eq!(
            next,
            BTreeMap::from([
                ("ironrdp-pdu", "0.2.0".to_owned()),
                ("ironrdp-session", "0.1.1".to_owned()),
                ("ironrdp-svc", "0.2.0".to_owned()),
            ])
        );
        assert_eq!(
            planned["ironrdp-session"].dependency_updates,
            BTreeSet::from(["ironrdp-svc".to_owned()])
        );
    }

    // oracle: regression Devolutions/IronRDP#2712, whose squash commit on `master` follows the tags of its release branch
    #[test]
    fn release_commits_are_not_counted_as_changes() {
        let dir = std::env::temp_dir().join(format!("xtask-commits-since-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("crates/ironrdp-pdu")).expect("create the test repository");
        let sh = Shell::new().expect("shell");
        sh.change_dir(&dir);

        let commit = |subject: &str| {
            let file = dir.join("crates/ironrdp-pdu/lib.rs");
            let previous = std::fs::read_to_string(&file).unwrap_or_default();
            std::fs::write(&file, format!("{previous}// {subject}\n")).expect("write a change");
            cmd!(sh, "git add --all").run().expect("git add");
            cmd!(
                sh,
                "git -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false commit --quiet --message {subject}"
            )
            .run()
            .expect("git commit");
        };

        cmd!(sh, "git init --quiet").run().expect("git init");
        commit("feat: first");
        cmd!(sh, "git -c tag.gpgsign=false tag ironrdp-pdu-v0.1.0")
            .run()
            .expect("git tag");
        commit("chore(release): prepare for publishing (#2712)");
        commit("fix: second");

        let count = commits_since(&sh, "ironrdp-pdu-v0.1.0", Path::new("crates/ironrdp-pdu"));
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(count.expect("count the commits"), 1);
    }

    // oracle: regression where `ironrdp-rdpei` uses `DvcProcessor::max_message_size`, new in `ironrdp-dvc` 0.10.1,
    // and is released after `ironrdp-dvc` 0.10.1 shipped, so "0.10" would still accept 0.10.0, which lacks it
    #[test]
    fn released_crate_requires_the_current_version_of_dependencies_left_out() {
        let mut dvc = package("ironrdp-dvc", &[]);
        dvc.version = v("0.10.1");
        let pdu = package("ironrdp-pdu", &[]);
        let rdpei = package("ironrdp-rdpei", &[("ironrdp-dvc", "^0.10"), ("ironrdp-pdu", "^0.1")]);
        let by_name = BTreeMap::from([("ironrdp-dvc", &dvc), ("ironrdp-pdu", &pdu), ("ironrdp-rdpei", &rdpei)]);
        let planned_at = |next: &str| Planned {
            last: v("0.1.0"),
            next: v(next),
            reasons: Vec::new(),
            dependency_updates: BTreeSet::new(),
            inherited_updates: Vec::new(),
        };
        let planned = BTreeMap::from([
            ("ironrdp-pdu".to_owned(), planned_at("0.1.1")),
            ("ironrdp-rdpei".to_owned(), planned_at("0.1.1")),
        ]);
        let manifest = concat!(
            "[dependencies]\n",
            "ironrdp-dvc = { path = \"../ironrdp-dvc\", version = \"0.10\" } # public\n",
            "ironrdp-pdu = { path = \"../ironrdp-pdu\", version = \"0.1\" }\n",
        );

        // `ironrdp-pdu` is released alongside, so its requirement takes its new version later, not its current one.
        assert_eq!(
            require_unreleased_versions(manifest, &rdpei, &by_name, &planned),
            concat!(
                "[dependencies]\n",
                "ironrdp-dvc = { path = \"../ironrdp-dvc\", version = \"0.10.1\" } # public\n",
                "ironrdp-pdu = { path = \"../ironrdp-pdu\", version = \"0.1\" }\n",
            )
        );
    }

    // oracle: reference crates/ironrdp-svc/CHANGELOG.md, "Update `ironrdp-pdu` public dependency to 0.11"
    #[test]
    fn dependency_requirement_is_shown_with_the_components_it_needs() {
        assert_eq!(requirement_display(v("0.11.0")), "0.11");
        assert_eq!(requirement_display(v("0.0.3")), "0.0.3");
        assert_eq!(requirement_display(v("1.4.2")), "1.4");
    }
}
