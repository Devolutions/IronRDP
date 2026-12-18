use std::collections::BTreeSet;

use crate::prelude::*;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum ProtectedSetting {
    Toml {
        table: &'static str,
        key: &'static str,
        value: &'static str,
    },
}

struct ProtectedSettingContext {
    pathspec: &'static str,
    settings: &'static [ProtectedSetting],
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct ProtectedSettingOccurrence {
    path: String,
    setting: ProtectedSetting,
}

const PROTECTED_SETTING_CONTEXTS: &[ProtectedSettingContext] = &[ProtectedSettingContext {
    pathspec: ":(glob)**/Cargo.toml",
    settings: &[
        ProtectedSetting::Toml {
            table: "lib",
            key: "doctest",
            value: "false",
        },
        ProtectedSetting::Toml {
            table: "lib",
            key: "test",
            value: "false",
        },
    ],
}];

pub fn fmt(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("FORMATTING");

    let output = cmd!(sh, "{CARGO} fmt --all -- --check").ignore_status().output()?;

    if !output.status.success() {
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        anyhow::bail!("Bad formatting, please run 'cargo +stable fmt --all'");
    }

    for (path, key) in SORTED_FEATURE_ARRAYS {
        let manifest = sh.read_file(path)?;
        check_sorted_array(&manifest, key).with_context(|| format!("{path}: `{key}`"))?;
    }

    println!("All good!");

    Ok(())
}

/// Feature arrays that many pull requests extend.
///
/// Each keeps one entry per line in sorted order, so that two pull requests adding different features change
/// different lines instead of both appending after the same last entry.
const SORTED_FEATURE_ARRAYS: &[(&str, &str)] = &[
    ("crates/ironrdp-client/Cargo.toml", "all = "),
    ("crates/ironrdp-testsuite-extra/Cargo.toml", "ironrdp-client = "),
];

/// Checks that the array opened by the first line starting with `key` has one quoted entry per line, in sorted order.
fn check_sorted_array(manifest: &str, key: &str) -> anyhow::Result<()> {
    let mut lines = manifest.lines().skip_while(|line| !line.starts_with(key));
    let opening = lines.next().context("key not found at the start of a line")?;

    if !opening.ends_with('[') {
        anyhow::bail!("expected the line to end with `[` and the entries to follow, found `{opening}`");
    }

    let mut previous: Option<&str> = None;

    for line in lines.map(str::trim) {
        if line.starts_with(']') {
            return Ok(());
        }

        let entry = line
            .strip_prefix('"')
            .and_then(|line| line.strip_suffix("\","))
            .filter(|entry| !entry.contains('"'))
            .with_context(|| format!("expected one quoted entry and a comma on the line, found `{line}`"))?;

        if let Some(previous) = previous {
            anyhow::ensure!(
                previous < entry,
                "entries must be sorted and unique, but `{entry}` follows `{previous}`"
            );
        }

        previous = Some(entry);
    }

    anyhow::bail!("array is not closed")
}

pub fn lints(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("LINTS");

    // TODO: when 1.74 is released use `--keep-going`: https://doc.rust-lang.org/nightly/cargo/reference/unstable.html#keep-going
    cmd!(
        sh,
        "{CARGO} clippy --workspace --all-targets --features helper,__bench --locked -- -D warnings"
    )
    .run()?;
    // The OpenH264 decoder tests sit behind `openh264-bundled`, which the workspace run above leaves off.
    cmd!(
        sh,
        "{CARGO} clippy -p ironrdp-egfx -p ironrdp-testsuite-core --all-targets --features ironrdp-egfx/openh264-bundled,ironrdp-testsuite-core/openh264-bundled --locked -- -D warnings"
    )
    .run()?;

    println!("All good!");

    Ok(())
}

pub fn typos(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("TYPOS-CLI");

    if !is_installed(sh, "typos") {
        anyhow::bail!("`typos-cli` binary is missing. Please run `cargo xtask check install`.");
    }

    cmd!(sh, "typos").run()?;

    println!("All good!");
    Ok(())
}

pub fn dependencies(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("DEPENDENCIES");

    // Dependency-graph invariants that must hold to keep crate boundaries slim.
    // Each pair `(package, banned)` asserts that `package` has no transitive
    // (non-dev) edge to `banned`, ensuring consumers can depend on the
    // former without pulling in the latter’s graph.
    const FORBIDDEN: &[(&str, &str)] = &[("ironrdp-session", "ironrdp-connector"), ("ironrdp-session", "sspi")];

    let mut violations = Vec::new();

    for &(package, banned) in FORBIDDEN {
        // `cargo tree -i` inverts the graph to show what depends on `banned`,
        // scoped to `package`’s subtree. When there is no such edge, cargo exits
        // non-zero with a "did not match any packages" error; a successful,
        // non-empty output means the forbidden edge is present.
        let output = cmd!(sh, "{CARGO} tree -p {package} -e no-dev -i {banned}")
            .ignore_status()
            .quiet()
            .output()?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected_no_match = format!("package ID specification `{banned}` did not match any packages");

        if output.status.success() && !stdout.trim().is_empty() {
            println!("Forbidden dependency edge: `{package}` depends on `{banned}`");
            print!("{stdout}");
            violations.push((package, banned));
        } else if output.status.success() || stderr.contains(expected_no_match.as_str()) {
            println!("`{package}` has no dependency on `{banned}` (good)");
        } else {
            print!("{stdout}");
            eprint!("{stderr}");
            anyhow::bail!("failed to inspect dependency edge `{package}` -> `{banned}`");
        }
    }

    if !violations.is_empty() {
        anyhow::bail!("forbidden dependency edge(s) detected, see output above");
    }

    println!("All good!");

    Ok(())
}

/// Checks each published crate with its dependencies resolved to the lowest versions their requirements accept,
/// so that a crate relying on more than its declared floor fails here rather than for a downstream user.
///
/// `cargo minimal-versions` leaves out unpublished crates and dev-dependencies, which never reach a downstream user,
/// and checks each crate on its own, so that a feature enabled by another crate does not hide a missing one.
/// Requirements on workspace crates are not exercised: a dependency with a `path` always resolves to the local crate.
pub fn minimal_versions(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("MINIMAL-VERSIONS");

    cargo_install(sh, &CARGO_HACK)?;
    cargo_install(sh, &CARGO_MINIMAL_VERSIONS)?;

    // `cargo minimal-versions` rewrites `Cargo.toml` files and `Cargo.lock` while it runs and restores them when it exits,
    // so a run killed before then leaves them modified.
    // `rustls` gives a TLS backend to the crates that depend on `ironrdp-tls` without one, which do not compile otherwise;
    // `--ignore-unknown-features` enables it only in the crates that define it.
    cmd!(
        sh,
        "{CARGO} minimal-versions check --workspace --ignore-private --features rustls --ignore-unknown-features --keep-going"
    )
    .run()?;

    println!("All good!");

    Ok(())
}

pub fn capture_files(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("CAPTURE-FILES");

    let captures = cmd!(
        sh,
        "git ls-files -z -- ':(glob,icase)**/*.pcap' ':(glob,icase)**/*.pcapng'"
    )
    .output()?
    .stdout;

    if !captures.is_empty() {
        anyhow::bail!(
            "packet captures must not be tracked; keep them under the ignored `bench-data` directory instead:\n{}",
            String::from_utf8_lossy(&captures).replace('\0', "\n").trim_end()
        );
    }

    println!("All good!");
    Ok(())
}

pub fn test_settings(sh: &Shell, base: &str, head: &str) -> anyhow::Result<()> {
    let _s = Section::new("TEST-SETTINGS");
    let mut base_settings = BTreeSet::new();
    let mut head_settings = BTreeSet::new();

    for context in PROTECTED_SETTING_CONTEXTS {
        let pathspec = context.pathspec;
        let changes = cmd!(
            sh,
            "git diff --name-status --find-renames --diff-filter=MRT {base} {head} -- {pathspec}"
        )
        .read()
        .with_context(|| format!("compare files matching {pathspec}"))?;

        for change in changes.lines() {
            let mut fields = change.split('\t');
            let status = fields.next().context("missing protected-setting change status")?;
            let base_path = fields.next().context("missing protected-setting path")?;
            let head_path = if status.starts_with('R') {
                fields.next().context("missing renamed protected-setting path")?
            } else {
                base_path
            };

            let base_file = git_file(sh, base, base_path)?;
            let head_file = git_file(sh, head, head_path)?;
            base_settings.extend(protected_settings(&base_file, head_path, context.settings));
            head_settings.extend(protected_settings(&head_file, head_path, context.settings));
        }
    }

    let removals = base_settings.difference(&head_settings).collect::<Vec<_>>();

    if !removals.is_empty() {
        let removals = removals
            .into_iter()
            .map(|occurrence| {
                let ProtectedSetting::Toml { table, key, value } = occurrence.setting;
                format!("- {}: `[{table}] {key} = {value}`", occurrence.path)
            })
            .collect::<Vec<_>>()
            .join("\n");

        anyhow::bail!("protected settings were removed or changed:\n{removals}");
    }

    println!("All good!");

    Ok(())
}

fn git_file(sh: &Shell, revision: &str, path: &str) -> anyhow::Result<String> {
    let object = format!("{revision}:{path}");
    cmd!(sh, "git show {object}")
        .read()
        .with_context(|| format!("read {path} at {revision}"))
}

fn protected_settings(
    file: &str,
    path: &str,
    protected_settings: &[ProtectedSetting],
) -> BTreeSet<ProtectedSettingOccurrence> {
    let mut table = "";
    let mut occurrences = BTreeSet::new();

    for line in file.lines() {
        let line = line.split_once('#').map_or(line, |(line, _)| line).trim();

        if let Some(table_name) = line.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            table = table_name;
        } else if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            let value = value.trim();

            for setting in protected_settings {
                let ProtectedSetting::Toml {
                    table: protected_table,
                    key: protected_key,
                    value: protected_value,
                } = *setting;

                if (table, key, value) == (protected_table, protected_key, protected_value) {
                    occurrences.insert(ProtectedSettingOccurrence {
                        path: path.to_owned(),
                        setting: *setting,
                    });
                }
            }
        }
    }

    occurrences
}

pub fn install(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("CHECK-INSTALL");

    cargo_install(sh, &TYPOS_CLI)?;
    cargo_install(sh, &CARGO_HACK)?;

    Ok(())
}

// Skip optimization for the two large integration suites but keep their dependencies optimized.
const CORE_PROFILE: &str = "profile.test.package.ironrdp-testsuite-core.opt-level=0";
const EXTRA_PROFILE: &str = "profile.test.package.ironrdp-testsuite-extra.opt-level=0";

fn workspace_tests(sh: &Shell) -> xshell::Cmd<'_> {
    // ActiveX would enable Remote Guard in the feature-off testsuites through Cargo feature unification.
    cmd!(
        sh,
        "{CARGO} test --workspace --exclude ironrdp-activex --locked --config {CORE_PROFILE} --config {EXTRA_PROFILE}"
    )
}

pub fn tests_compile(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("TESTS-COMPILE");
    cmd!(sh, "{CARGO} test --locked -p xtask --bin xtask --no-run").run()?;
    workspace_tests(sh).arg("--no-run").run()?;
    cmd!(sh, "{CARGO} test -p ironrdp-activex --locked --no-run").run()?;
    cmd!(sh, "{CARGO} test --locked -p ffi --lib --no-run").run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-rdpsnd-native --features capture --lib --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-tls --test native_tls --features native-tls --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-server --test tls_provider --features helper,rustls-ring --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-tls --test rustls_provider --features rustls-ring --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-tls --test rustls_provider --features rustls --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-server --test tls_provider --no-default-features --features helper,rustls-ring --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-server --test tls_provider --no-default-features --features helper --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-mstsgu --test http_auth --features native-tls --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-mstsgu --test tcp_options --features native-tls,test-support --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-mstsgu --test tcp_options --features rustls,test-support --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-mstsgu --test http_auth --features native-tls,smartcard --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-rdpeudp-tokio --features ice --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-rdpeudp-tokio --features ice,rustls-ring --locked --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-testsuite-core --features remote-guard --locked --config {CORE_PROFILE} --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-testsuite-extra --features remote-guard --locked --config {EXTRA_PROFILE} --no-run"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-egfx -p ironrdp-testsuite-core --features ironrdp-egfx/openh264-bundled,ironrdp-testsuite-core/openh264-bundled --locked --config {CORE_PROFILE} --no-run"
    )
    .run()?;
    println!("All good!");
    Ok(())
}

pub fn tests_run(sh: &Shell) -> anyhow::Result<()> {
    cmd!(sh, "{CARGO} test --locked -p xtask --bin xtask").run()?;
    tests_run_base(sh)?;
    tests_run_feature_variants(sh)
}

pub fn tests_run_base(sh: &Shell) -> anyhow::Result<()> {
    tests_run_workspace(sh)?;
    tests_run_activex(sh)
}

pub fn tests_run_workspace(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("TESTS-RUN-WORKSPACE");
    workspace_tests(sh).run()?;
    println!("All good!");
    Ok(())
}

pub fn tests_run_activex(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("TESTS-RUN-ACTIVEX");
    cmd!(sh, "{CARGO} test -p ironrdp-activex --locked").run()?;
    println!("All good!");
    Ok(())
}

pub fn tests_run_feature_variants(sh: &Shell) -> anyhow::Result<()> {
    tests_run_package_variants(sh)?;
    tests_run_testsuite_variants(sh)
}

pub fn tests_run_package_variants(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("TESTS-RUN-PACKAGE-VARIANTS");
    cmd!(sh, "{CARGO} test --locked -p ffi --lib").run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-rdpsnd-native --features capture --lib --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-tls --test native_tls --features native-tls --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-server --test tls_provider --features helper,rustls-ring --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-tls --test rustls_provider --features rustls-ring --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-tls --test rustls_provider --features rustls --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-server --test tls_provider --no-default-features --features helper,rustls-ring --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-server --test tls_provider --no-default-features --features helper --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-mstsgu --test http_auth --features native-tls --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-mstsgu --test tcp_options --features native-tls,test-support --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-mstsgu --test tcp_options --features rustls,test-support --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-mstsgu --test http_auth --features native-tls,smartcard --locked"
    )
    .run()?;
    cmd!(sh, "{CARGO} test -p ironrdp-rdpeudp-tokio --features ice --locked").run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-rdpeudp-tokio --features ice,rustls-ring --locked"
    )
    .run()?;
    println!("All good!");
    Ok(())
}

pub fn tests_run_testsuite_variants(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("TESTS-RUN-TESTSUITE-VARIANTS");
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-testsuite-core --features remote-guard --locked --config {CORE_PROFILE} -- connector::remote_guard"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-testsuite-extra --features remote-guard --locked --config {EXTRA_PROFILE} -- client::remote_guard"
    )
    .run()?;
    // The workspace run leaves `openh264-bundled` off. These run whole targets, so a test
    // gated on it anywhere in these crates is not left out.
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-egfx --features openh264-bundled --lib --locked"
    )
    .run()?;
    cmd!(
        sh,
        "{CARGO} test -p ironrdp-testsuite-core --features openh264-bundled --locked --config {CORE_PROFILE}"
    )
    .run()?;
    println!("All good!");
    Ok(())
}

pub fn lock_files(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("CHECK-LOCKS");

    // Note that we can’t really use the --locked option of cargo, because to
    // run xtask, we need to compile it using cargo first, and thus the lock
    // files are already "refreshed" as far as cargo is concerned. Instead,
    // this task will check for modifications to the lock files using git-status
    // porcelain. The side benefit is that we can check for npm lock files too.

    const LOCK_FILES: &[&str] = &[
        "Cargo.lock",
        "fuzz/Cargo.lock",
        "web-client/iron-remote-desktop/package-lock.json",
        "web-client/iron-remote-desktop-rdp/package-lock.json",
        "web-client/iron-svelte-client/package-lock.json",
    ];

    let output = cmd!(sh, "git status --porcelain --untracked-files=no")
        .args(LOCK_FILES)
        .read()?;

    if !output.is_empty() {
        cmd!(sh, "git status").run()?;
        anyhow::bail!("one or more lock files are changed, you should commit those");
    }

    println!("All good!");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: mutant a sorted array with one entry per line, closed inside an inline table, is rejected
    #[test]
    fn accepts_sorted_entries_one_per_line() {
        let manifest =
            "dep = { path = \"../dep\", features = [\n    \"__test\",\n    \"nano\",\n    \"nano-side\",\n] }\n";

        assert!(check_sorted_array(manifest, "dep = ").is_ok());
    }

    // oracle: mutant every entry on the opening line, the form two pull requests both rewrite, is accepted
    #[test]
    fn rejects_entries_on_the_opening_line() {
        let manifest = "dep = { path = \"../dep\", features = [\"nano\", \"sound\"] }\nother = \"1\"\n";

        assert!(check_sorted_array(manifest, "dep = ").is_err());
    }

    // oracle: mutant an entry appended after the last one instead of at its sorted place is accepted
    #[test]
    fn rejects_an_entry_out_of_order() {
        let manifest = "all = [\n    \"clipboard\",\n    \"sound\",\n    \"rdpdr\",\n]\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }

    // oracle: mutant two entries sharing a line, which two pull requests both rewrite, are accepted
    #[test]
    fn rejects_two_entries_on_one_line() {
        let manifest = "all = [\n    \"clipboard\", \"rdpdr\",\n    \"sound\",\n]\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }

    // oracle: mutant the same feature added twice, as two pull requests adding it would, is accepted
    #[test]
    fn rejects_a_duplicate_entry() {
        let manifest = "all = [\n    \"clipboard\",\n    \"sound\",\n    \"sound\",\n]\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }

    // oracle: mutant an array whose closing `]` is missing is accepted
    #[test]
    fn rejects_an_unclosed_array() {
        let manifest = "all = [\n    \"clipboard\",\n    \"sound\",\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }

    // oracle: mutant a renamed or removed key, which leaves nothing checked, is accepted
    #[test]
    fn rejects_a_missing_key() {
        let manifest = "everything = [\n    \"clipboard\",\n]\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }
}
