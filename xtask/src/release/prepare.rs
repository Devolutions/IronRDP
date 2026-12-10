//! Prepares the release PR: chooses the crates to release and their versions, then writes manifests, lockfiles and changelogs.

use core::fmt::Write as _;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::conventional::{self, Change};
use super::{Package, Release, Status, Version, changelog, plan, public_dependencies, requirement_accepts};
use crate::prelude::*;

pub struct PrepareOptions {
    /// Where to write the release PR description.
    pub pr_body: Option<PathBuf>,
    /// Whether cargo-semver-checks may raise a version that commits mark as non-breaking.
    pub semver_checks: bool,
}

/// A crate in the release being prepared.
struct Planned {
    last: Version,
    next: Version,
    reasons: Vec<String>,
    /// Workspace dependencies whose release this crate's requirement no longer accepts.
    dependency_updates: BTreeSet<String>,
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
    let workspace_names: BTreeSet<&str> = packages.iter().map(|package| package.name.as_str()).collect();
    let tags = super::released_versions(sh, &workspace_names)?;
    let order = super::topological_order(&packages);
    let statuses = super::statuses(&order, &tags);
    let by_name: BTreeMap<&str, &Package> = packages
        .iter()
        .map(|package| (package.name.as_str(), package))
        .collect();

    let mut planned: BTreeMap<String, Planned> = BTreeMap::new();
    let mut awaiting = Vec::new();

    for package in &order {
        let Some(&Status::Releasable { last }) = statuses.get(package.name.as_str()) else {
            continue;
        };

        anyhow::ensure!(
            last <= package.version,
            "`{}` is at {}, behind its latest tag {last}",
            package.name,
            package.version
        );

        // A merged release whose publication has not completed: the publish job's re-run finishes it.
        if last < package.version && has_release_section(sh, package, package.version)? {
            awaiting.push(format!("`{}` {}", package.name, package.version));
            continue;
        }

        let commits = conventional::log(sh, &format!("{}..HEAD", package.tag(last)), package.dir())?;
        let releasing: Vec<_> = commits.iter().filter(|commit| commit.triggers_release()).collect();

        if releasing.is_empty() && last == package.version {
            continue;
        }

        let change = releasing
            .iter()
            .map(|commit| commit.change())
            .max()
            .unwrap_or(Change::Patch);
        let mut reasons = Vec::new();

        if !releasing.is_empty() {
            reasons.push(format!("{} commit(s) since {last}", releasing.len()));
        }

        if last < package.version {
            reasons.push(format!("manifest already at {}", package.version));
        }

        planned.insert(
            package.name.clone(),
            Planned {
                last,
                next: last.bumped(change).max(package.version),
                reasons,
                dependency_updates: BTreeSet::new(),
            },
        );
    }

    // Releasing on top of them would plan their versions again, or move their requirements away from what crates.io may already hold.
    anyhow::ensure!(
        awaiting.is_empty(),
        "merged releases are not published yet, re-run the `Release crates` job of the release merge first: {}",
        awaiting.join(", ")
    );

    let semver_results = if options.semver_checks {
        semver_checks(sh, &by_name, &mut planned)
    } else {
        Vec::new()
    };

    propagate(sh, &order, &statuses, &mut planned)?;

    if planned.is_empty() {
        println!("No crate needs a release");
    } else {
        apply(sh, &packages, &by_name, &planned)?;
    }

    if let Some(path) = &options.pr_body {
        let body = pr_body(&order, &statuses, &planned, &semver_results);
        sh.write_file(path, body)?;
    }

    Ok(())
}

fn has_release_section(sh: &Shell, package: &Package, version: Version) -> anyhow::Result<bool> {
    let path = package.changelog_path();

    Ok(sh.path_exists(&path) && changelog::section(&sh.read_file(&path)?, version).is_some())
}

/// Raises the versions that cargo-semver-checks finds too small, returning one result line per crate checked.
///
/// A crate whose check cannot run keeps the version its commits call for, and its result says so.
fn semver_checks(
    sh: &Shell,
    by_name: &BTreeMap<&str, &Package>,
    planned: &mut BTreeMap<String, Planned>,
) -> Vec<String> {
    let mut results = Vec::new();

    for (name, plan) in planned.iter_mut().filter(|(_, plan)| !plan.is_breaking()) {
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
            Ok((0, 0)) => format!("`{name}`: no semver update required"),
            Ok((major, minor)) => {
                let change = if major > 0 { Change::Breaking } else { Change::Feature };
                let raised = plan.last.bumped(change).max(plan.next);

                if raised != plan.next {
                    plan.reasons.push("semver-checks".to_owned());
                    plan.next = raised;
                }

                format!("`{name}`: {major} major and {minor} minor check(s) failed, releasing {raised}")
            }
            Err(error) => format!("`{name}`: not checked ({error})"),
        };

        println!("{line}");
        results.push(line);
    }

    results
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
    sh: &Shell,
    order: &[&Package],
    statuses: &BTreeMap<&str, Status>,
    planned: &mut BTreeMap<String, Planned>,
) -> anyhow::Result<()> {
    let mut public_deps = BTreeMap::new();

    for package in order {
        let manifest = sh.read_file(&package.manifest_path)?;
        public_deps.insert(package.name.as_str(), public_dependencies(&manifest));
    }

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

        if package.version != plan.next {
            let manifest = sh.read_file(&package.manifest_path)?;
            let manifest = super::set_package_version(&manifest, package.version, plan.next)
                .with_context(|| format!("find the package version of `{name}`"))?;
            sh.write_file(&package.manifest_path, manifest)?;
        }

        let manifest = sh.read_file(&package.manifest_path)?;
        let public = public_dependencies(&manifest);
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
            .collect();

        let section = changelog::render(sh, package, plan.last, plan.next)?;
        let section = changelog::add_build_entries(&section, &entries);
        let changelog_path = package.changelog_path();
        let existing = if sh.path_exists(&changelog_path) {
            Some(sh.read_file(&changelog_path)?)
        } else {
            None
        };

        sh.write_file(
            &changelog_path,
            changelog::insert(existing.as_deref(), changelog_header, &section),
        )?;
    }

    let manifests = packages
        .iter()
        .map(|package| package.manifest_path.as_path())
        .chain(core::iter::once(Path::new("fuzz/Cargo.toml")));

    for path in manifests {
        let manifest = planned.iter().fold(sh.read_file(path)?, |manifest, (name, plan)| {
            super::set_requirement(&manifest, name, plan.next)
        });
        sh.write_file(path, manifest)?;
    }

    cmd!(sh, "{CARGO} update").run()?;
    cmd!(sh, "{CARGO} update --manifest-path fuzz/Cargo.toml").run()?;

    Ok(())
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
    semver_results: &[String],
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

    if !semver_results.is_empty() {
        body.push_str("\n## Semver checks\n\n");

        for result in semver_results {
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

    body.push_str(
        "\n---\n\nPush review fixes as commits on this branch: the daily regeneration leaves the branch alone while it carries them. \
         Merging publishes the crates from this branch's head.\n",
    );

    body
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: reference cargo-semver-checks 0.52.0 summary line
    #[test]
    fn failed_check_counts_are_read_from_the_summary() {
        let output = "     Checked [   0.010s] 208 checks: 205 pass, 3 fail, 0 warn, 71 skip\n\n     Summary semver requires new major version: 2 major and 1 minor checks failed\n";

        assert_eq!(failed_checks(output), Some((2, 1)));
    }

    // oracle: mutant treating output without a summary, such as a build failure, as passing
    #[test]
    fn output_without_a_summary_has_no_counts() {
        assert_eq!(failed_checks("error: could not compile `ironrdp-tls`"), None);
    }

    // oracle: reference crates/ironrdp-svc/CHANGELOG.md, "Update `ironrdp-pdu` public dependency to 0.11"
    #[test]
    fn dependency_requirement_is_shown_with_the_components_it_needs() {
        let v = |value| Version::parse(value).expect("valid version");

        assert_eq!(requirement_display(v("0.11.0")), "0.11");
        assert_eq!(requirement_display(v("0.0.3")), "0.0.3");
        assert_eq!(requirement_display(v("1.4.2")), "1.4");
    }
}
