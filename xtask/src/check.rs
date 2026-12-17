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

    println!("All good!");

    Ok(())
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

mod agent_executable {
    use anyhow::Context as _;

    // Read Cargo's actual executable path, including any configured target directory or target triple.
    pub(super) fn from_cargo_messages(messages: &str) -> anyhow::Result<String> {
        use tinyjson::JsonValue;

        let mut agent = None;
        // External tools, including procedural macros, can also write to Cargo's stdout.
        for line in messages.lines().filter(|line| line.starts_with('{')) {
            let Ok(JsonValue::Object(message)) = line.parse::<JsonValue>() else {
                continue;
            };
            if !matches!(message.get("reason"), Some(JsonValue::String(reason)) if reason == "compiler-artifact") {
                continue;
            }
            let (Some(JsonValue::Object(target)), Some(JsonValue::Object(profile))) =
                (message.get("target"), message.get("profile"))
            else {
                continue;
            };
            let Some(JsonValue::Array(kinds)) = target.get("kind") else {
                continue;
            };
            if matches!(target.get("name"), Some(JsonValue::String(name)) if name == "ironrdp-agent")
                && matches!(kinds.as_slice(), [JsonValue::String(kind)] if kind == "bin")
                && matches!(profile.get("test"), Some(JsonValue::Boolean(false)))
            {
                let path = message
                    .get("executable")
                    .and_then(JsonValue::get::<String>)
                    .context("missing ironrdp-agent executable path")?;
                anyhow::ensure!(
                    agent.is_none(),
                    "multiple ironrdp-agent executables in workspace test build"
                );
                agent = Some(path.clone());
            }
        }
        agent.context("workspace test build did not produce ironrdp-agent")
    }

    #[test]
    fn finds_the_prebuilt_agent_in_the_configured_target_directory() -> anyhow::Result<()> {
        // oracle: spec The Cargo Book, External tools §Artifact messages.
        let messages = r#"a message from a procedural macro
{"unrelated":true}
{"reason":"compiler-artifact"}
{"reason":"compiler-artifact","target":{"name":"ironrdp-agent","kind":["bin"]},"profile":{"test":true},"executable":"deps/test"}
{"reason":"compiler-artifact","target":{"name":"another-tool","kind":["bin"]},"profile":{"test":false},"executable":"another-tool"}
{"reason":"build-finished","success":true}"#;
        assert!(from_cargo_messages(messages).is_err());
        let agent = r#"{"reason":"compiler-artifact","target":{"name":"ironrdp-agent","kind":["bin"]},"profile":{"test":false},"fresh":true,"executable":"custom path/ironrdp-agent"}"#;
        assert_eq!(
            from_cargo_messages(&format!("{agent}\n{messages}"))?,
            "custom path/ironrdp-agent"
        );
        Ok(())
    }
}

pub fn tests_run_workspace(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("TESTS-RUN-WORKSPACE");
    // Discover the binary in the same feature graph that will run the tests.
    let messages = workspace_tests(sh)
        .args(["--no-run", "--message-format=json-render-diagnostics"])
        .read()?;
    workspace_tests(sh)
        .env("IRONRDP_AGENT_EXE", agent_executable::from_cargo_messages(&messages)?)
        .run()?;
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
