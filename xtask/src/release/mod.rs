//! Crate releases: the release PR that `prepare` writes, the crates.io publication that `publish` performs, and the public-dependency rule both apply.

mod changelog;
mod inherited;
mod prepare;
mod publish;
mod registry;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use tinyjson::JsonValue;

pub use self::prepare::{PrepareOptions, prepare};
pub use self::publish::{publish, tag};
use crate::prelude::*;

/// Installs the tools that `prepare` runs.
pub fn install(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("RELEASE-INSTALL");

    cargo_install(sh, &GIT_CLIFF)?;
    cargo_install(sh, &CARGO_SEMVER_CHECKS)?;

    Ok(())
}

/// The version change a release calls for, ordered from the smallest to the largest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    Patch,
    Feature,
    Breaking,
}

/// A crate version as `major.minor.patch`, without pre-release or build metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    /// Parses `major.minor.patch`, rejecting pre-release and build metadata, which release tags never carry.
    fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('.');
        let version = Self {
            major: parts.next()?.parse().ok()?,
            minor: parts.next()?.parse().ok()?,
            patch: parts.next()?.parse().ok()?,
        };
        parts.next().is_none().then_some(version)
    }

    /// Whether a caret requirement on `self` rejects `other`, a version no older than `self`, which is when Cargo treats the change as breaking.
    ///
    /// A caret requirement on `self` accepts exactly the versions from `self` up to, excluding, `self.next_breaking()`, as described in [Caret requirements].
    ///
    /// [Caret requirements]: https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#caret-requirements
    fn is_incompatible_with(self, other: Self) -> bool {
        self.next_breaking() <= other
    }

    /// The smallest version that a caret requirement on `self` rejects, as described in [Caret requirements].
    ///
    /// [Caret requirements]: https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#caret-requirements
    fn next_breaking(self) -> Self {
        if self.major != 0 {
            Self {
                major: self.major + 1,
                minor: 0,
                patch: 0,
            }
        } else if self.minor != 0 {
            Self {
                major: 0,
                minor: self.minor + 1,
                patch: 0,
            }
        } else {
            Self {
                major: 0,
                minor: 0,
                patch: self.patch + 1,
            }
        }
    }

    /// The version that follows `self` for a release with the given change.
    ///
    /// A feature takes a minor release from 1.0 on and a patch release before, where a minor release is breaking.
    fn bumped(self, change: Change) -> Self {
        match change {
            Change::Breaking => self.next_breaking(),
            Change::Feature if self.major != 0 => Self {
                major: self.major,
                minor: self.minor + 1,
                patch: 0,
            },
            Change::Feature | Change::Patch => Self {
                patch: self.patch + 1,
                ..self
            },
        }
    }
}

impl core::fmt::Display for Version {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// A workspace crate being released: its version differs from its last `<name>-v<version>` tag.
#[derive(Debug)]
struct Release {
    name: String,
    previous: Version,
    current: Version,
    /// Workspace dependencies marked `# public` in the crate's manifest, as described in [the public-dependency guidance].
    ///
    /// [the public-dependency guidance]: ../../.agents/skills/public-dependency/SKILL.md
    public_deps: BTreeSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Bump {
    name: String,
    previous: Version,
    current: Version,
    required: Version,
    /// The public dependencies whose breaking release forces this one.
    because_of: Vec<String>,
}

/// Finds released crates whose public dependencies take a breaking release while they do not.
///
/// A crate that exposes a dependency's types breaks its users when that dependency breaks,
/// so it needs a breaking release too, and so do the crates exposing it in turn.
fn plan(releases: &[Release]) -> Vec<Bump> {
    let mut breaking: BTreeSet<&str> = releases
        .iter()
        .filter(|release| release.previous.is_incompatible_with(release.current))
        .map(|release| release.name.as_str())
        .collect();

    let mut bumps = Vec::new();

    loop {
        let mut changed = false;

        for release in releases {
            if breaking.contains(release.name.as_str()) {
                continue;
            }

            let because_of: Vec<String> = release
                .public_deps
                .iter()
                .filter(|dep| breaking.contains(dep.as_str()))
                .cloned()
                .collect();

            if because_of.is_empty() {
                continue;
            }

            breaking.insert(release.name.as_str());
            bumps.push(Bump {
                name: release.name.clone(),
                previous: release.previous,
                current: release.current,
                required: release.previous.next_breaking(),
                because_of,
            });
            changed = true;
        }

        if !changed {
            return bumps;
        }
    }
}

/// Returns the names of the dependencies marked `# public` in a manifest's non-dev dependency tables.
///
/// The marker and its meaning are described in [the public-dependency guidance].
///
/// [the public-dependency guidance]: ../../.agents/skills/public-dependency/SKILL.md
fn public_dependencies(manifest: &str) -> BTreeSet<String> {
    let mut section = "";
    let mut deps = BTreeSet::new();

    for line in manifest.lines() {
        let line = line.trim();

        if let Some(header) = line.strip_prefix('[') {
            section = header.trim_end_matches(']');
            continue;
        }

        if !is_dependency_table(section) || section.ends_with("dev-dependencies") {
            continue;
        }

        let (value, comment) = split_comment(line);

        if !comment.is_some_and(|comment| comment.trim_start().starts_with("public")) {
            continue;
        }

        if let Some((name, _)) = value.split_once('=') {
            deps.insert(name.trim().to_owned());
        }
    }

    deps
}

/// Whether a table header such as `dependencies` or `target.'cfg(windows)'.dev-dependencies` names a dependency table.
fn is_dependency_table(section: &str) -> bool {
    matches!(
        section.rsplit('.').next(),
        Some("dependencies" | "build-dependencies" | "dev-dependencies")
    )
}

/// Splits a manifest line at its comment, ignoring `#` inside strings.
#[expect(
    clippy::string_slice,
    reason = "the index is that of an ASCII `#`, so it is a character boundary"
)]
fn split_comment(line: &str) -> (&str, Option<&str>) {
    let mut in_string = false;

    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_string = !in_string,
            '#' if !in_string => return (&line[..idx], Some(&line[idx + 1..])),
            _ => {}
        }
    }

    (line, None)
}

/// Rewrites the `[package]` version of a manifest.
fn set_package_version(manifest: &str, from: Version, to: Version) -> Option<String> {
    let mut section = "";
    let mut done = false;
    let mut out = String::with_capacity(manifest.len());
    let expected = format!("version = \"{from}\"");
    let (from, to) = (from.to_string(), to.to_string());

    for line in manifest.split_inclusive('\n') {
        let trimmed = line.trim();

        if let Some(header) = trimmed.strip_prefix('[') {
            section = header.trim_end_matches(']');
        }

        if !done && section == "package" && trimmed == expected {
            out.push_str(&line.replacen(&from, &to, 1));
            done = true;
        } else {
            out.push_str(line);
        }
    }

    done.then_some(out)
}

/// Returns the index just past the opening quote of the `version` key's value in an inline dependency table.
///
/// Only a key outside strings counts, so a path or feature containing `version` is skipped.
#[expect(
    clippy::string_slice,
    reason = "every index comes from `char_indices` or follows an ASCII token, so it is a character boundary"
)]
fn inline_table_version_start(value: &str) -> Option<usize> {
    let mut in_string = false;
    let mut previous = None;

    for (idx, ch) in value.char_indices() {
        if ch == '"' {
            in_string = !in_string;
        }

        if !in_string && matches!(previous, Some('{' | ',')) {
            if let Some(rest) = value[idx..].strip_prefix("version") {
                let after_key = rest.trim_start();

                if let Some(after_equals) = after_key.strip_prefix('=') {
                    let after_equals = after_equals.trim_start();

                    if after_equals.starts_with('"') {
                        return Some(value.len() - after_equals.len() + 1);
                    }
                }
            }
        }

        if !ch.is_whitespace() {
            previous = Some(ch);
        }
    }

    None
}

/// How many components a rewritten requirement has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Precision {
    /// As many as the requirement had, as in `"0.9"` becoming `"0.10"`.
    Kept,
    /// The whole new version, as in `"0.10"` becoming `"0.10.1"`,
    /// for a crate released alongside its dependency, which may use what only the new version has.
    Full,
}

/// Rewrites every requirement on `name` in a manifest's dependency tables so that it accepts `to`.
///
/// The requirement keeps its operator, and its number of components unless `precision` asks for the full version.
#[expect(
    clippy::string_slice,
    reason = "every index is that of an ASCII quote or operator found in the line, so it is a character boundary"
)]
fn set_requirement(manifest: &str, name: &str, to: Version, precision: Precision) -> String {
    let mut section = "";
    let mut out = String::with_capacity(manifest.len());

    for line in manifest.split_inclusive('\n') {
        let trimmed = line.trim();

        if let Some(header) = trimmed.strip_prefix('[') {
            section = header.trim_end_matches(']');
        }

        let is_dependency_line = is_dependency_table(section)
            && trimmed
                .strip_prefix(name)
                .is_some_and(|rest| rest.trim_start().starts_with('='));

        if !is_dependency_line {
            out.push_str(line);
            continue;
        }

        let (value, _) = split_comment(line);
        let requirement_start = if value.contains('{') {
            inline_table_version_start(value)
        } else {
            value.find('"').map(|quote| quote + 1)
        };

        let Some(start) = requirement_start else {
            out.push_str(line);
            continue;
        };
        let Some(len) = line[start..].find('"') else {
            out.push_str(line);
            continue;
        };

        let requirement = &line[start..start + len];
        let operator_len = requirement.len() - requirement.trim_start_matches(['^', '~', '=']).len();
        let components = match precision {
            Precision::Kept => requirement[operator_len..].split('.').count(),
            Precision::Full => 3,
        };
        let new_requirement = [to.major, to.minor, to.patch]
            .iter()
            .take(components)
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(".");

        out.push_str(&line[..start + operator_len]);
        out.push_str(&new_requirement);
        out.push_str(&line[start + len..]);
    }

    out
}

/// Rewrites the release header that `prepare` renders from `cliff.toml`, including its compare link.
fn set_changelog_version(changelog: &str, name: &str, bump: &Bump) -> Option<String> {
    let (previous, current, required) = (bump.previous, bump.current, bump.required);
    let old = format!(
        "## [[{current}](https://github.com/Devolutions/IronRDP/compare/{name}-v{previous}...{name}-v{current})]"
    );
    let new = format!(
        "## [[{required}](https://github.com/Devolutions/IronRDP/compare/{name}-v{previous}...{name}-v{required})]"
    );

    changelog.contains(&old).then(|| changelog.replacen(&old, &new, 1))
}

/// Whether a dependency requirement, such as `^0.11` from `cargo metadata`, accepts `version`,
/// by the matching Cargo applies, as described in [Specifying Dependencies].
///
/// Returns `None` for a requirement that does not parse.
///
/// [Specifying Dependencies]: https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html
fn requirement_accepts(requirement: &str, version: Version) -> Option<bool> {
    let requirement = semver::VersionReq::parse(requirement).ok()?;
    let version = semver::Version::new(version.major, version.minor, version.patch);

    Some(requirement.matches(&version))
}

struct Package {
    name: String,
    version: Version,
    manifest_path: PathBuf,
    publish: bool,
    /// Workspace crates this one depends on, outside dev-dependencies, which `cargo publish` drops when they have no version.
    deps: Vec<Dependency>,
    /// Workspace crates this one dev-depends on with a version, which `cargo publish` keeps and resolves,
    /// so that they must be on crates.io first.
    dev_deps: Vec<String>,
    settings: Settings,
}

impl Package {
    fn dir(&self) -> &Path {
        self.manifest_path.parent().unwrap_or_else(|| Path::new("."))
    }

    fn changelog_path(&self) -> PathBuf {
        self.dir().join("CHANGELOG.md")
    }

    fn tag(&self, version: Version) -> String {
        format!("{}-v{version}", self.name)
    }
}

struct Dependency {
    name: String,
    requirement: String,
}

/// Per-crate release settings, read from `[package.metadata.release]`.
#[derive(Default)]
struct Settings {
    /// Features enabled when `cargo publish` verifies the crate, for a crate that does not build without one.
    publish_features: Vec<String>,
    /// Skips the build `cargo publish` runs, for a crate whose platform requirements the publishing runner does not meet.
    no_verify: bool,
    /// Creates a GitHub Release for each published version, which `release-binaries.yml` attaches binaries to.
    github_release: bool,
}

impl Settings {
    fn parse(metadata: &JsonValue) -> anyhow::Result<Self> {
        let Some(release) = object_field(metadata, "release") else {
            return Ok(Self::default());
        };

        let publish_features = match object_field(release, "publish-features") {
            None => Vec::new(),
            Some(JsonValue::Array(features)) => features
                .iter()
                .map(|feature| feature.get::<String>().cloned().context("feature is not a string"))
                .collect::<anyhow::Result<_>>()?,
            Some(_) => anyhow::bail!("`publish-features` is not an array"),
        };

        let flag = |key| match object_field(release, key) {
            None => Ok(false),
            Some(JsonValue::Boolean(value)) => Ok(*value),
            Some(_) => Err(anyhow::anyhow!("`{key}` is not a boolean")),
        };

        Ok(Self {
            publish_features,
            no_verify: flag("no-verify")?,
            github_release: flag("github-release")?,
        })
    }
}

fn object_field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.get::<HashMap<String, JsonValue>>()?.get(key)
}

/// Whether a publishable crate can be released, and from which version.
enum Status {
    Releasable { last: Version },
    Held { reason: String },
}

/// Returns the workspace packages ordered so that each comes after the workspace crates it depends on,
/// including those it dev-depends on with a version, which `cargo publish` resolves too.
///
/// Fails on a cycle, which only versioned dev-dependencies can form, since no publication order satisfies it.
fn topological_order(packages: &[Package]) -> anyhow::Result<Vec<&Package>> {
    let by_name: BTreeMap<&str, &Package> = packages
        .iter()
        .map(|package| (package.name.as_str(), package))
        .collect();
    let mut visited = BTreeSet::new();
    let mut path = Vec::new();
    let mut order = Vec::with_capacity(packages.len());

    for package in packages {
        visit(package, &by_name, &mut visited, &mut path, &mut order)?;
    }

    return Ok(order);

    fn visit<'a>(
        package: &'a Package,
        by_name: &BTreeMap<&str, &'a Package>,
        visited: &mut BTreeSet<&'a str>,
        path: &mut Vec<&'a str>,
        order: &mut Vec<&'a Package>,
    ) -> anyhow::Result<()> {
        let name = package.name.as_str();

        if path.contains(&name) {
            let cycle: Vec<&str> = path
                .iter()
                .copied()
                .skip_while(|visiting| *visiting != name)
                .chain([name])
                .collect();
            anyhow::bail!(
                "workspace dependencies form a cycle, {}: `cargo publish` resolves versioned dev-dependencies, \
                 so remove the `version` of a dev-dependency in the cycle, which `cargo publish` then drops",
                cycle.join(" -> ")
            );
        }

        if !visited.insert(name) {
            return Ok(());
        }

        path.push(name);

        let deps = package
            .deps
            .iter()
            .map(|dep| dep.name.as_str())
            .chain(package.dev_deps.iter().map(String::as_str));

        for dep in deps {
            if let Some(dep) = by_name.get(dep) {
                visit(dep, by_name, visited, path, order)?;
            }
        }

        path.pop();
        order.push(package);

        Ok(())
    }
}

/// What decides which crates can be released, read once by `prepare` and `publish` so that both agree on it.
struct ReleaseState<'a> {
    /// Every workspace crate, dependencies first.
    order: Vec<&'a Package>,
    /// The status of every publishable crate.
    statuses: BTreeMap<&'a str, Status>,
    /// The versions crates.io holds of each publishable crate.
    published: BTreeMap<String, BTreeSet<Version>>,
}

impl ReleaseState<'_> {
    /// Whether crates.io holds the version of `package` in its manifest.
    fn is_published(&self, package: &Package) -> bool {
        self.published
            .get(&package.name)
            .is_some_and(|versions| versions.contains(&package.version))
    }
}

fn release_state<'a>(sh: &Shell, packages: &'a [Package]) -> anyhow::Result<ReleaseState<'a>> {
    let workspace_names: BTreeSet<&str> = packages.iter().map(|package| package.name.as_str()).collect();
    let tags = released_versions(sh, &workspace_names)?;
    let order = topological_order(packages)?;
    let mut published = BTreeMap::new();

    for package in order.iter().filter(|package| package.publish) {
        published.insert(package.name.clone(), registry::published_versions(sh, &package.name)?);
    }

    let statuses = statuses(&order, &tags, &published);

    Ok(ReleaseState {
        order,
        statuses,
        published,
    })
}

/// Decides which publishable crates can be released, from their latest `<name>-v<version>` tags and their versions on crates.io.
///
/// Trusted publishing cannot create a crate, so a crate crates.io does not hold is held until it is published manually once.
/// A published crate without a tag is held too, since its tag marks where the history of its next release starts.
/// A crate depending on a held or unpublishable workspace crate is held as well, since crates.io would not resolve that dependency.
fn statuses<'a>(
    order: &[&'a Package],
    tags: &BTreeMap<String, Version>,
    published: &BTreeMap<String, BTreeSet<Version>>,
) -> BTreeMap<&'a str, Status> {
    let mut statuses = BTreeMap::new();

    for package in order.iter().filter(|package| package.publish) {
        // INVARIANT: dependencies come first in `order`, so a dependency without a status is not publishable.
        let blocking_dep = package
            .deps
            .iter()
            .find_map(|dep| match statuses.get(dep.name.as_str()) {
                None => Some(format!("depends on `{}`, which is not published", dep.name)),
                Some(Status::Held { .. }) => Some(format!("depends on `{}`, which is held", dep.name)),
                Some(Status::Releasable { .. }) => None,
            });

        let latest_published = published.get(&package.name).and_then(|versions| versions.last());

        let status = match (latest_published, tags.get(&package.name), blocking_dep) {
            (None, _, _) => Status::Held {
                reason: format!(
                    "not on crates.io: publish it once by hand and push its `{}` tag, as the publish-new-crate skill describes",
                    package.tag(package.version)
                ),
            },
            (Some(&version), None, _) => Status::Held {
                reason: format!(
                    "on crates.io as {version} without a release tag: push `{}` at the commit it was published from",
                    package.tag(version)
                ),
            },
            (Some(_), Some(_), Some(reason)) => Status::Held { reason },
            (Some(_), Some(&last), None) => Status::Releasable { last },
        };

        statuses.insert(package.name.as_str(), status);
    }

    statuses
}

pub fn check_public_deps(sh: &Shell, fix: bool) -> anyhow::Result<()> {
    let _s = Section::new("RELEASE-PUBLIC-DEPS");

    let packages = workspace_packages(sh)?;
    let workspace_names: BTreeSet<&str> = packages.iter().map(|package| package.name.as_str()).collect();
    let tags = released_versions(sh, &workspace_names)?;
    let mut releases = Vec::new();

    for package in packages.iter().filter(|package| package.publish) {
        let Some(&previous) = tags.get(&package.name) else {
            continue;
        };

        if previous == package.version {
            continue;
        }

        let manifest = sh.read_file(&package.manifest_path)?;
        let public_deps = public_dependencies(&manifest)
            .into_iter()
            .filter(|dep| workspace_names.contains(dep.as_str()))
            .collect();

        releases.push(Release {
            name: package.name.clone(),
            previous,
            current: package.version,
            public_deps,
        });
    }

    let bumps = plan(&releases);

    if bumps.is_empty() {
        println!("Every released crate whose public dependencies break takes a breaking release too (good)");
        return Ok(());
    }

    for bump in &bumps {
        println!(
            "`{}` {} -> {} must be at least {}: its public dependencies {} take a breaking release",
            bump.name,
            bump.previous,
            bump.current,
            bump.required,
            bump.because_of.join(", ")
        );
    }

    if !fix {
        anyhow::bail!(
            "{} crate(s) need a breaking release, run with `--fix` to apply them",
            bumps.len()
        );
    }

    apply(sh, &packages, &bumps)?;

    println!("Applied {} version bump(s)", bumps.len());

    Ok(())
}

fn apply(sh: &Shell, packages: &[Package], bumps: &[Bump]) -> anyhow::Result<()> {
    for bump in bumps {
        let package = packages
            .iter()
            .find(|package| package.name == bump.name)
            .context("bumped crate is not a workspace package")?;

        let manifest = sh.read_file(&package.manifest_path)?;
        let manifest = set_package_version(&manifest, bump.current, bump.required)
            .with_context(|| format!("find the package version of `{}`", bump.name))?;
        sh.write_file(&package.manifest_path, manifest)?;

        let changelog_path = package
            .manifest_path
            .parent()
            .context("manifest has no parent directory")?
            .join("CHANGELOG.md");

        if sh.path_exists(&changelog_path) {
            let changelog = sh.read_file(&changelog_path)?;

            let changelog = set_changelog_version(&changelog, &bump.name, bump)
                .with_context(|| format!("find the generated release header in {}", changelog_path.display()))?;
            sh.write_file(&changelog_path, changelog)?;
        }
    }

    let versions: Vec<(&str, Version)> = bumps.iter().map(|bump| (bump.name.as_str(), bump.required)).collect();
    // Only the bumped crates change, so that fixing requirements does not also update third-party dependencies.
    // `prepare` already wrote full versions in the manifests of released crates, and keeping the precision keeps them full.
    set_requirements(sh, packages, &versions, &BTreeSet::new(), &["--workspace"])
}

/// Points every requirement on the given crates at their new versions, in the workspace and fuzz manifests,
/// then refreshes both lockfiles with `cargo update {update_args}`.
///
/// The precision of each manifest's requirements comes from [`requirement_manifests`].
fn set_requirements(
    sh: &Shell,
    packages: &[Package],
    versions: &[(&str, Version)],
    released: &BTreeSet<&str>,
    update_args: &[&str],
) -> anyhow::Result<()> {
    for (path, precision) in requirement_manifests(packages, released) {
        let manifest = versions.iter().fold(sh.read_file(path)?, |manifest, &(name, version)| {
            set_requirement(&manifest, name, version, precision)
        });
        sh.write_file(path, manifest)?;
    }

    cmd!(sh, "{CARGO} update {update_args...}").run()?;
    cmd!(sh, "{CARGO} update {update_args...} --manifest-path fuzz/Cargo.toml").run()?;

    Ok(())
}

/// Returns the manifests whose requirements on workspace crates are rewritten, with the precision each takes.
///
/// In the manifests of the `released` crates, a requirement becomes the full new version.
/// Elsewhere, including the fuzz manifest, a requirement keeps its number of components, so in a crate left out
/// of the release, a short requirement that still accepts the new version stays as it is.
fn requirement_manifests<'a>(packages: &'a [Package], released: &BTreeSet<&str>) -> Vec<(&'a Path, Precision)> {
    packages
        .iter()
        .map(|package| {
            let precision = if released.contains(package.name.as_str()) {
                Precision::Full
            } else {
                Precision::Kept
            };
            (package.manifest_path.as_path(), precision)
        })
        .chain(core::iter::once((Path::new("fuzz/Cargo.toml"), Precision::Kept)))
        .collect()
}

fn workspace_packages(sh: &Shell) -> anyhow::Result<Vec<Package>> {
    let metadata = crate::cargo_metadata(sh)?;
    let packages: &Vec<JsonValue> = metadata["packages"].get().context("cargo metadata has no packages")?;
    let workspace_names: BTreeSet<&str> = packages
        .iter()
        .filter_map(|package| package["name"].get::<String>().map(String::as_str))
        .collect();

    packages
        .iter()
        .map(|package| {
            let name: &String = package["name"].get().context("package has no name")?;
            let version: &String = package["version"].get().context("package has no version")?;
            let manifest_path: &String = package["manifest_path"].get().context("package has no manifest_path")?;
            let manifest_path = Path::new(manifest_path);
            // `publish = false` is reported as an empty registry list.
            let publish = match &package["publish"] {
                JsonValue::Array(registries) => !registries.is_empty(),
                _ => true,
            };

            let mut deps: Vec<Dependency> = Vec::new();
            let mut dev_deps: Vec<String> = Vec::new();
            let dependencies: &Vec<JsonValue> = package["dependencies"].get().context("package has no dependencies")?;

            for dependency in dependencies {
                let dep_name: &String = dependency["name"].get().context("dependency has no name")?;
                let is_dev = dependency["kind"].get::<String>().is_some_and(|kind| kind == "dev");
                let is_local = object_field(dependency, "path").is_some();

                if !is_local || !workspace_names.contains(dep_name.as_str()) {
                    continue;
                }

                let requirement: &String = dependency["req"].get().context("dependency has no req")?;

                if is_dev {
                    // A path dev-dependency without a version is reported as `*`.
                    if requirement != "*" && !dev_deps.contains(dep_name) {
                        dev_deps.push(dep_name.clone());
                    }

                    continue;
                }

                // A dependency listed for several targets appears once per target.
                if deps.iter().any(|dep| dep.name == *dep_name) {
                    continue;
                }

                deps.push(Dependency {
                    name: dep_name.clone(),
                    requirement: requirement.clone(),
                });
            }

            let settings = Settings::parse(&package["metadata"])
                .with_context(|| format!("read `[package.metadata.release]` of `{name}`"))?;

            Ok(Package {
                name: name.clone(),
                version: Version::parse(version)
                    .with_context(|| format!("unsupported version of `{name}`: {version}"))?,
                manifest_path: manifest_path
                    .strip_prefix(sh.current_dir())
                    .unwrap_or(manifest_path)
                    .to_path_buf(),
                publish,
                deps,
                dev_deps,
                settings,
            })
        })
        .collect()
}

fn released_versions(sh: &Shell, workspace_names: &BTreeSet<&str>) -> anyhow::Result<BTreeMap<String, Version>> {
    let tags = cmd!(sh, "git tag --list *-v*").read()?;
    Ok(latest_versions(&tags, workspace_names))
}

/// Returns the latest released version of each workspace crate, from its `<name>-v<version>` tags, one per line.
fn latest_versions(tags: &str, workspace_names: &BTreeSet<&str>) -> BTreeMap<String, Version> {
    let mut versions = BTreeMap::new();

    for tag in tags.lines() {
        let Some((name, version)) = tag.rsplit_once("-v") else {
            continue;
        };

        if !workspace_names.contains(name) {
            continue;
        }

        let Some(version) = Version::parse(version) else {
            println!("Ignoring tag `{tag}`: its version is not `major.minor.patch`");
            continue;
        };

        versions
            .entry(name.to_owned())
            .and_modify(|latest: &mut Version| *latest = (*latest).max(version))
            .or_insert(version);
    }

    versions
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn v(value: &str) -> Version {
        Version::parse(value).expect("valid version")
    }

    fn release(name: &str, previous: &str, current: &str, public_deps: &[&str]) -> Release {
        Release {
            name: name.to_owned(),
            previous: v(previous),
            current: v(current),
            public_deps: public_deps.iter().map(|dep| (*dep).to_owned()).collect(),
        }
    }

    // oracle: spec Cargo Book, Specifying Dependencies §Caret requirements
    #[rstest]
    #[case::minor_after_1_0("1.2.3", "1.9.0", false)]
    #[case::major_after_1_0("1.2.3", "2.0.0", true)]
    #[case::patch_before_1_0("0.2.3", "0.2.9", false)]
    #[case::minor_before_1_0("0.2.3", "0.3.0", true)]
    #[case::patch_before_0_1("0.0.3", "0.0.4", true)]
    fn caret_compatibility(#[case] from: &str, #[case] to: &str, #[case] incompatible: bool) {
        assert_eq!(v(from).is_incompatible_with(v(to)), incompatible);
    }

    // oracle: spec Cargo Book, Specifying Dependencies §Caret requirements
    #[rstest]
    #[case::after_1_0("1.2.3", "2.0.0")]
    #[case::before_1_0("0.10.1", "0.11.0")]
    #[case::before_0_1("0.0.2", "0.0.3")]
    fn next_breaking_version(#[case] from: &str, #[case] expected: &str) {
        assert_eq!(v(from).next_breaking(), v(expected));
    }

    // oracle: mutant accepting a pre-release, build metadata, or a version with too few or too many components
    #[rstest]
    #[case::pre_release("0.10.0-rc.1")]
    #[case::build_metadata("0.10.0+build")]
    #[case::two_components("0.10")]
    #[case::four_components("0.10.0.1")]
    fn versions_other_than_major_minor_patch_are_rejected(#[case] value: &str) {
        assert_eq!(Version::parse(value), None);
    }

    // oracle: regression Devolutions/IronRDP#2240
    #[test]
    fn patch_release_exposing_a_broken_dependency_needs_a_breaking_release() {
        let releases = [
            release("ironrdp-pdu", "0.10.0", "0.11.0", &[]),
            release("ironrdp-svc", "0.9.0", "0.9.1", &["ironrdp-pdu"]),
        ];

        assert_eq!(
            plan(&releases),
            [Bump {
                name: "ironrdp-svc".to_owned(),
                previous: v("0.9.0"),
                current: v("0.9.1"),
                required: v("0.10.0"),
                because_of: vec!["ironrdp-pdu".to_owned()],
            }]
        );
    }

    // oracle: regression Devolutions/IronRDP#2240
    #[test]
    fn breaking_releases_propagate_through_chains_of_public_dependencies() {
        let releases = [
            release("ironrdp-echo", "0.5.0", "0.5.1", &["ironrdp-dvc"]),
            release("ironrdp-dvc", "0.9.0", "0.9.1", &["ironrdp-pdu"]),
            release("ironrdp-pdu", "0.10.0", "0.11.0", &[]),
        ];

        let bumped: Vec<String> = plan(&releases).into_iter().map(|bump| bump.name).collect();

        assert_eq!(bumped, ["ironrdp-dvc", "ironrdp-echo"]);
    }

    // oracle: spec .agents/skills/public-dependency/SKILL.md §Public dependency
    #[test]
    fn private_dependencies_do_not_force_a_breaking_release() {
        let releases = [
            release("ironrdp-pdu", "0.10.0", "0.11.0", &[]),
            release("ironrdp-tokio", "0.11.0", "0.11.1", &[]),
        ];

        assert_eq!(plan(&releases), []);
    }

    // oracle: spec .agents/skills/public-dependency/SKILL.md §Public dependency
    #[test]
    fn public_dependencies_come_from_marked_non_dev_entries() {
        let manifest = r#"
[package]
name = "example"

[dependencies]
ironrdp-pdu = { path = "../ironrdp-pdu", version = "0.10" } # public (PduResult type)
ironrdp-core = { path = "../ironrdp-core", version = "0.3" }
tracing = "0.1" # public

[target.'cfg(windows)'.dependencies]
ironrdp-dvc = { version = "0.9", path = "../ironrdp-dvc", features = ["x#y"] } # public

[dev-dependencies]
ironrdp-svc = { path = "../ironrdp-svc", version = "0.9" } # public
"#;

        assert_eq!(
            public_dependencies(manifest),
            ["ironrdp-dvc", "ironrdp-pdu", "tracing"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );
    }

    // oracle: mutant dropping the trailing comment or the requirement's precision
    #[test]
    fn requirement_keeps_its_precision_and_comment() {
        let manifest = "[dependencies]\nironrdp-pdu = { path = \"../ironrdp-pdu\", version = \"0.10\" } # public\n";

        assert_eq!(
            set_requirement(manifest, "ironrdp-pdu", v("0.11.0"), Precision::Kept),
            "[dependencies]\nironrdp-pdu = { path = \"../ironrdp-pdu\", version = \"0.11\" } # public\n"
        );
    }

    // oracle: regression review of Devolutions/IronRDP#2241, a `version` substring inside an earlier quoted value
    #[test]
    fn requirement_after_a_value_containing_version_is_found() {
        let manifest = "[dependencies]\nironrdp-pdu = { path = \"../a-version-b\", version = \"0.10\" }\n";

        assert_eq!(
            set_requirement(manifest, "ironrdp-pdu", v("0.11.0"), Precision::Kept),
            "[dependencies]\nironrdp-pdu = { path = \"../a-version-b\", version = \"0.11\" }\n"
        );
    }

    // oracle: regression Devolutions/IronRDP#2713, where the requirements of released crates kept their precision
    #[test]
    fn only_released_manifests_take_full_versions() {
        let packages = [
            package("ironrdp-rdpei", true, &["ironrdp-dvc"]),
            package("ironrdp-dvc", true, &[]),
            package("ironrdp-session", true, &["ironrdp-dvc"]),
        ];
        let released = BTreeSet::from(["ironrdp-rdpei", "ironrdp-dvc"]);

        let manifests: Vec<(String, Precision)> = requirement_manifests(&packages, &released)
            .into_iter()
            .map(|(path, precision)| (path.to_string_lossy().replace('\\', "/"), precision))
            .collect();

        assert_eq!(
            manifests,
            [
                ("crates/ironrdp-rdpei/Cargo.toml".to_owned(), Precision::Full),
                ("crates/ironrdp-dvc/Cargo.toml".to_owned(), Precision::Full),
                ("crates/ironrdp-session/Cargo.toml".to_owned(), Precision::Kept),
                ("fuzz/Cargo.toml".to_owned(), Precision::Kept),
            ]
        );
    }

    // oracle: mutant comparing tag versions as strings, which ranks 0.9.0 above 0.10.0
    #[test]
    fn latest_tag_is_chosen_by_version() {
        let names = BTreeSet::from(["ironrdp-pdu"]);
        let tags = "ironrdp-pdu-v0.9.0\nironrdp-pdu-v0.10.0\nironrdp-pdu-v0.2.0\n";

        assert_eq!(
            latest_versions(tags, &names),
            BTreeMap::from([("ironrdp-pdu".to_owned(), v("0.10.0"))])
        );
    }

    // oracle: mutant splitting at the first `-v`, which would cut a crate named like `ironrdp-vmconnect`
    #[test]
    fn tag_name_is_split_at_the_last_version_marker() {
        let names = BTreeSet::from(["ironrdp-vmconnect"]);

        assert_eq!(
            latest_versions("ironrdp-vmconnect-v0.1.0\n", &names),
            BTreeMap::from([("ironrdp-vmconnect".to_owned(), v("0.1.0"))])
        );
    }

    // oracle: mutant keeping tags of crates outside the workspace or with versions that do not parse
    #[test]
    fn foreign_and_unparsable_tags_are_ignored() {
        let names = BTreeSet::from(["ironrdp-pdu"]);
        let tags = "other-crate-v1.0.0\nironrdp-pdu-v0.10.0-rc.1\n";

        assert_eq!(latest_versions(tags, &names), BTreeMap::new());
    }

    // oracle: mutant matching a crate whose name only starts with the bumped one
    #[test]
    fn requirement_on_a_crate_sharing_the_name_prefix_is_kept() {
        let manifest = "[dependencies]\nironrdp-pdu-extra = { version = \"0.1\" }\n";

        assert_eq!(
            set_requirement(manifest, "ironrdp-pdu", v("0.11.0"), Precision::Kept),
            manifest
        );
    }

    // oracle: mutant skipping a dependency table, whose requirement would then no longer resolve to the workspace crate
    #[rstest]
    #[case::dev_dependencies("dev-dependencies")]
    #[case::build_dependencies("build-dependencies")]
    #[case::target_dependencies("target.'cfg(windows)'.dependencies")]
    fn requirement_in_every_dependency_table_is_updated(#[case] table: &str) {
        let manifest = format!("[{table}]\nironrdp-pdu = \"0.10.1\"\n");

        assert_eq!(
            set_requirement(&manifest, "ironrdp-pdu", v("0.11.0"), Precision::Kept),
            format!("[{table}]\nironrdp-pdu = \"0.11.0\"\n")
        );
    }

    // oracle: spec Cargo Book, Specifying Dependencies, whose caret, tilde and exact operators prefix the version
    #[rstest]
    #[case::caret("^0.10", "^0.11")]
    #[case::tilde("~0.10.1", "~0.11.0")]
    #[case::exact("=0.10.1", "=0.11.0")]
    fn requirement_keeps_its_operator(#[case] from: &str, #[case] expected: &str) {
        let manifest = format!("[dependencies]\nironrdp-pdu = {{ version = \"{from}\" }}\n");

        assert_eq!(
            set_requirement(&manifest, "ironrdp-pdu", v("0.11.0"), Precision::Kept),
            format!("[dependencies]\nironrdp-pdu = {{ version = \"{expected}\" }}\n")
        );
    }

    // oracle: regression Devolutions/IronRDP#2713, where `ironrdp-rdpei` 0.3.1 uses `DvcProcessor::max_message_size`,
    // new in `ironrdp-dvc` 0.10.1, but was released requiring "0.10"
    #[test]
    fn released_crate_requires_the_full_new_version() {
        let manifest = "[dependencies]\nironrdp-dvc = { path = \"../ironrdp-dvc\", version = \"0.10\" } # public\n";

        assert_eq!(
            set_requirement(manifest, "ironrdp-dvc", v("0.10.1"), Precision::Full),
            "[dependencies]\nironrdp-dvc = { path = \"../ironrdp-dvc\", version = \"0.10.1\" } # public\n"
        );
    }

    // oracle: mutant raising requirements of crates left out of the release, which then change without being released
    #[test]
    fn requirement_kept_at_its_precision_still_accepts_a_patch_release() {
        let manifest = "[dependencies]\nironrdp-dvc = { path = \"../ironrdp-dvc\", version = \"0.10\" }\n";

        assert_eq!(
            set_requirement(manifest, "ironrdp-dvc", v("0.10.1"), Precision::Kept),
            manifest
        );
    }

    // oracle: mutant applying the full version only to `[dependencies]`, leaving a short requirement in another table
    #[rstest]
    #[case::dependencies("dependencies")]
    #[case::dev_dependencies("dev-dependencies")]
    #[case::build_dependencies("build-dependencies")]
    #[case::target_dependencies("target.'cfg(windows)'.dependencies")]
    #[case::target_dev_dependencies("target.'cfg(windows)'.dev-dependencies")]
    fn full_version_is_written_in_every_dependency_table(#[case] table: &str) {
        let manifest = format!("[{table}]\nironrdp-dvc = \"0.10\"\n");

        assert_eq!(
            set_requirement(&manifest, "ironrdp-dvc", v("0.10.1"), Precision::Full),
            format!("[{table}]\nironrdp-dvc = \"0.10.1\"\n")
        );
    }

    // oracle: spec Cargo Book, Specifying Dependencies, whose caret, tilde and exact operators prefix the version
    #[rstest]
    #[case::bare("0.10", "0.10.1")]
    #[case::caret("^0.10", "^0.10.1")]
    #[case::tilde("~0.10", "~0.10.1")]
    #[case::exact("=0.10.0", "=0.10.1")]
    fn full_version_keeps_the_operator(#[case] from: &str, #[case] expected: &str) {
        let manifest = format!("[dependencies]\nironrdp-dvc = {{ version = \"{from}\", path = \"../ironrdp-dvc\" }}\n");

        assert_eq!(
            set_requirement(&manifest, "ironrdp-dvc", v("0.10.1"), Precision::Full),
            format!("[dependencies]\nironrdp-dvc = {{ version = \"{expected}\", path = \"../ironrdp-dvc\" }}\n")
        );
    }

    // oracle: mutant whose `Display` and `parse` disagree on the component order or separator
    #[test]
    fn version_display_round_trips_through_parse() {
        let components = [0, 1, 9, 10, u64::MAX];

        for major in components {
            for minor in components {
                for patch in components {
                    let version = Version { major, minor, patch };
                    assert_eq!(Version::parse(&version.to_string()), Some(version));
                }
            }
        }
    }

    // oracle: spec Cargo Book, Specifying Dependencies §Caret, §Tilde and §Comparison requirements
    #[rstest]
    #[case::caret_two_components_before_1_0("^0.11", "0.11.3", Some(true))]
    #[case::caret_two_components_breaking("^0.11", "0.12.0", Some(false))]
    #[case::bare_three_components("0.3.0", "0.3.1", Some(true))]
    #[case::caret_after_1_0("^1.2", "1.9.0", Some(true))]
    #[case::caret_major("^1.2", "2.0.0", Some(false))]
    #[case::caret_0_0("^0.0.3", "0.0.4", Some(false))]
    #[case::tilde("~0.10.1", "0.10.9", Some(true))]
    #[case::tilde_minor("~1.2.3", "1.3.0", Some(false))]
    #[case::exact("=0.3.1", "0.3.2", Some(false))]
    #[case::caret_major_zero("^0", "0.9.0", Some(true))]
    #[case::caret_major_zero_reaching_1_0("^0", "1.0.0", Some(false))]
    #[case::caret_0_0_two_components("^0.0", "0.1.0", Some(false))]
    #[case::comparison(">=1", "2.0.0", Some(true))]
    #[case::several_comparators("^0.1, <0.1.5", "0.1.2", Some(true))]
    #[case::several_comparators_upper_bound("^0.1, <0.1.5", "0.1.5", Some(false))]
    #[case::not_a_requirement("latest", "0.1.0", None)]
    fn requirement_acceptance(#[case] requirement: &str, #[case] version: &str, #[case] expected: Option<bool>) {
        assert_eq!(requirement_accepts(requirement, v(version)), expected);
    }

    // oracle: reference semver crate `Op::Exact` docs, where `=I.J` means `>=I.J.0, <I.(J+1).0`, the matching Cargo applies to requirements
    #[rstest]
    #[case::same_minor("=1.2", "1.2.5", Some(true))]
    #[case::next_minor("=1.2", "1.3.0", Some(false))]
    fn exact_requirement_with_two_components(
        #[case] requirement: &str,
        #[case] version: &str,
        #[case] expected: Option<bool>,
    ) {
        assert_eq!(requirement_accepts(requirement, v(version)), expected);
    }

    // oracle: reference crates/ironrdp-core/CHANGELOG.md 0.2.1, a feature released as a patch before 1.0; spec Cargo Book, SemVer Compatibility for the rest
    #[rstest]
    #[case::patch(Change::Patch, "0.10.1", "0.10.2")]
    #[case::feature_before_1_0(Change::Feature, "0.10.1", "0.10.2")]
    #[case::feature_after_1_0(Change::Feature, "1.2.3", "1.3.0")]
    #[case::breaking_before_1_0(Change::Breaking, "0.10.1", "0.11.0")]
    #[case::breaking_after_1_0(Change::Breaking, "1.2.3", "2.0.0")]
    fn bumped_versions(#[case] change: Change, #[case] from: &str, #[case] expected: &str) {
        assert_eq!(v(from).bumped(change), v(expected));
    }

    fn package(name: &str, publish: bool, deps: &[&str]) -> Package {
        Package {
            name: name.to_owned(),
            version: v("0.1.0"),
            manifest_path: PathBuf::from(format!("crates/{name}/Cargo.toml")),
            publish,
            deps: deps
                .iter()
                .map(|dep| Dependency {
                    name: (*dep).to_owned(),
                    requirement: "^0.1".to_owned(),
                })
                .collect(),
            dev_deps: Vec::new(),
            settings: Settings::default(),
        }
    }

    /// The held crates with their reasons.
    fn held<'a>(statuses: &'a BTreeMap<&str, Status>) -> BTreeMap<&'a str, &'a str> {
        statuses
            .iter()
            .filter_map(|(name, status)| match status {
                Status::Held { reason } => Some((*name, reason.as_str())),
                Status::Releasable { .. } => None,
            })
            .collect()
    }

    fn versions(entries: &[(&str, &str)]) -> BTreeMap<String, Version> {
        entries
            .iter()
            .map(|(name, version)| ((*name).to_owned(), v(version)))
            .collect()
    }

    /// crates.io holding exactly the given versions.
    fn published(entries: &[(&str, &str)]) -> BTreeMap<String, BTreeSet<Version>> {
        entries
            .iter()
            .map(|(name, version)| ((*name).to_owned(), BTreeSet::from([v(version)])))
            .collect()
    }

    // oracle: spec crates.io trusted publishing, which cannot create a crate, and Cargo Book, Publishing, which needs every dependency on crates.io
    #[test]
    fn unpublished_crates_hold_their_dependants() {
        let packages = [
            package("ironrdp-agent", true, &["ironrdp-daemon"]),
            package("ironrdp-daemon", true, &["ironrdp-pdu"]),
            package("ironrdp-pdu", true, &[]),
        ];
        let released = versions(&[("ironrdp-agent", "0.1.0"), ("ironrdp-pdu", "0.1.0")]);
        let on_crates_io = published(&[("ironrdp-agent", "0.1.0"), ("ironrdp-pdu", "0.1.0")]);

        let order = topological_order(&packages).expect("no cycle");
        let statuses = statuses(&order, &released, &on_crates_io);
        let held = held(&statuses);

        assert_eq!(
            held.keys().copied().collect::<Vec<_>>(),
            ["ironrdp-agent", "ironrdp-daemon"]
        );
        assert!(held["ironrdp-agent"].contains("`ironrdp-daemon`"));
        assert!(held["ironrdp-daemon"].contains("not on crates.io"));
        assert!(matches!(statuses["ironrdp-pdu"], Status::Releasable { .. }));
    }

    // oracle: mutant taking a release tag as proof of publication, or releasing a published crate whose history has no starting tag
    #[test]
    fn tag_and_publication_are_both_required() {
        let packages = [
            package("ironrdp-tagged", true, &[]),
            package("ironrdp-published", true, &[]),
        ];
        let tags = versions(&[("ironrdp-tagged", "0.1.0")]);
        let published = published(&[("ironrdp-published", "0.2.0")]);

        let order = topological_order(&packages).expect("no cycle");
        let statuses = statuses(&order, &tags, &published);
        let held = held(&statuses);

        assert_eq!(held.len(), 2);
        // The tag to push is the one of the published version, where the next release's history starts.
        assert!(held["ironrdp-published"].contains("`ironrdp-published-v0.2.0`"));
        assert!(held["ironrdp-tagged"].contains("not on crates.io"));
    }

    // oracle: spec Cargo Book, Publishing §cargo publish, which rejects a dependency that is not on the registry
    #[test]
    fn dependency_on_an_unpublishable_crate_holds_the_dependant() {
        let packages = [
            package("ironrdp-a", true, &["ironrdp-internal"]),
            package("ironrdp-internal", false, &[]),
        ];
        let released = versions(&[("ironrdp-a", "0.1.0")]);
        let on_crates_io = published(&[("ironrdp-a", "0.1.0")]);

        let order = topological_order(&packages).expect("no cycle");
        let statuses = statuses(&order, &released, &on_crates_io);
        let held = held(&statuses);

        assert_eq!(held.keys().copied().collect::<Vec<_>>(), ["ironrdp-a"]);
        assert!(held["ironrdp-a"].contains("`ironrdp-internal`"));
    }

    // oracle: spec Cargo Book, Publishing, where a dependency must be on crates.io before its dependants
    #[test]
    fn dependencies_come_first() {
        let packages = [
            package("ironrdp-session", true, &["ironrdp-svc", "ironrdp-pdu"]),
            package("ironrdp-svc", true, &["ironrdp-pdu"]),
            package("ironrdp-pdu", true, &[]),
        ];

        let order = topological_order(&packages).expect("no cycle");
        let position = |name: &str| order.iter().position(|package| package.name == name);

        assert_eq!(order.len(), packages.len());

        for package in &packages {
            for dep in &package.deps {
                assert!(
                    position(&dep.name) < position(&package.name),
                    "`{}` comes before its dependency `{}`",
                    package.name,
                    dep.name
                );
            }
        }
    }

    // oracle: regression review of Devolutions/IronRDP#2713, where `ironrdp` and `ironrdp-blocking` patch releases
    // raise the versioned dev-dependency of `ironrdp` to the new `ironrdp-blocking`, which `cargo publish` resolves
    #[test]
    fn versioned_dev_dependencies_come_first() {
        let mut ironrdp = package("ironrdp", true, &[]);
        ironrdp.dev_deps = vec!["ironrdp-blocking".to_owned()];
        let packages = [ironrdp, package("ironrdp-blocking", true, &[])];

        let order: Vec<&str> = topological_order(&packages)
            .expect("no cycle")
            .iter()
            .map(|package| package.name.as_str())
            .collect();

        assert_eq!(order, ["ironrdp-blocking", "ironrdp"]);
    }

    // oracle: spec Cargo Book, Publishing, where a versioned dev-dependency must be on crates.io first,
    // which no order satisfies when it depends back on the crate
    #[test]
    fn dev_dependency_cycle_is_reported() {
        let mut ironrdp_pdu = package("ironrdp-pdu", true, &[]);
        ironrdp_pdu.dev_deps = vec!["ironrdp-svc".to_owned()];
        let packages = [ironrdp_pdu, package("ironrdp-svc", true, &["ironrdp-pdu"])];

        let error = topological_order(&packages).err().expect("the cycle is reported");

        assert!(
            error.to_string().contains("ironrdp-pdu -> ironrdp-svc -> ironrdp-pdu"),
            "{error}"
        );
    }

    fn svc_bump() -> Bump {
        Bump {
            name: "ironrdp-svc".to_owned(),
            previous: v("0.9.0"),
            current: v("0.9.1"),
            required: v("0.10.0"),
            because_of: vec!["ironrdp-pdu".to_owned()],
        }
    }

    // oracle: reference crates/ironrdp-svc/CHANGELOG.md, whose release headers are rendered from cliff.toml
    #[test]
    fn changelog_header_and_compare_link_take_the_required_version() {
        let changelog = "## [[0.9.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.9.0...ironrdp-svc-v0.9.1)] - 2026-10-26\n";

        assert_eq!(
            set_changelog_version(changelog, "ironrdp-svc", &svc_bump()).as_deref(),
            Some(
                "## [[0.10.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.9.0...ironrdp-svc-v0.10.0)] - 2026-10-26\n"
            )
        );
    }

    // oracle: mutant reporting success when the generated header is missing, which would leave a stale version in the changelog
    #[test]
    fn changelog_without_the_generated_header_is_reported() {
        assert_eq!(
            set_changelog_version("## [Unreleased]\n", "ironrdp-svc", &svc_bump()),
            None
        );
    }

    // oracle: mutant rewriting a dependency requirement that happens to equal the package version
    #[test]
    fn only_the_package_version_changes() {
        let manifest = "[package]\nname = \"x\"\nversion = \"0.9.1\"\n\n[dependencies]\ny = { version = \"0.9.1\" }\n";

        assert_eq!(
            set_package_version(manifest, v("0.9.1"), v("0.10.0")).as_deref(),
            Some("[package]\nname = \"x\"\nversion = \"0.10.0\"\n\n[dependencies]\ny = { version = \"0.9.1\" }\n")
        );
    }
}
