const HELP: &str = "\
cargo xtask

USAGE:
  cargo xtask [OPTIONS] [TASK]

FLAGS:
  -h, --help      Prints help information
  -v, --verbose   Prints additional execution traces

TASKS:
  bootstrap               Install all requirements for development
  bench corpus-fetch      Fetch and verify the pinned benchmark capture corpus
  bench corpus-list       List pinned benchmark capture corpus metadata
  bench rfx-decode [--filter <REGEX>] [--save-baseline <NAME>] [--baseline <NAME>]
                          Run the native RemoteFX decode benchmark
  bench rfx-decode-wasm [--simd]
                          Build the RemoteFX decode benchmark for WASM and run it under Node
  check fmt               Check formatting
  check lints             Check lints
  check locks             Check for dirty or staged lock files not yet committed
  check dependencies      Check dependency-graph invariants between crates
  check captures          Reject tracked packet capture files
  check minimal-versions  Check published crates with dependencies at their minimal versions
  check test-inventory    List workspace test and doctest candidates without running tests
  check test-settings --base <REV> --head <REV>
                          Prevent removal of protected Cargo test settings
  check tests [--no-run] [--group <GROUP>]
                          Compile tests without running them, or run all tests / one group
                          (GROUP: base | workspace | activex | feature-variants | package-variants | testsuite-variants)
                          base runs the workspace without ActiveX, then ActiveX separately
                          feature-variants runs both package-variants and testsuite-variants
  check typos             Check for typos in the codebase
  check features          Run every feature-matrix case sequentially
  check features --case <NAME>
                          Run a single feature-matrix case
  check features --list [--format <FMT>]
                          List feature-matrix cases (fmt: human (default) | github-matrix)
  check install           Install all requirements for check tasks
  ci                      Run all checks required on CI
  clean                   Clean workspace
  pr check-message [--event-file <PATH>]
                          Validate a pull request title and body from a GitHub event
  release install         Install the tools release prepare needs (git-cliff, cargo-semver-checks)
  release prepare [--pr-body <PATH>] [--no-semver-checks] [--breaking <CRATE>]...
                          Bump the versions, requirements, lockfiles and changelogs of the
                          crates changed since their last release, optionally writing the
                          release PR description; --breaking forces a breaking release
  release publish [--dry-run]
                          Publish the releasable crates whose version is not on crates.io yet
  release tag [--dry-run] Tag the published versions that have no tag on origin yet, and create
                          their GitHub Releases
  release check-public-deps [--fix]
                          Require a breaking release for released crates whose public
                          dependencies take one, applying the bumps with --fix
  fuzz corpus-fetch       Fetch fuzzing corpus from Azure storage
  fuzz corpus-min [--target <NAME>]
                          Minify fuzzing corpus for a specific target (or all if unspecified)
  fuzz corpus-push        Push fuzzing corpus to Azure storage
  fuzz coverage [--target <NAME>]
                          Run a target (or all targets) against its existing corpus and
                          print per-file line coverage
  fuzz install            Install dependencies required for fuzzing
  fuzz list [--format <FMT>]
                          List fuzz targets (fmt: human (default) | github-matrix)
  fuzz run [--duration <SECONDS>] [--target <NAME>]
                          Fuzz a specific target if any or all targets for a limited duration (default is 5s)
  wasm check              Ensure WASM module is compatible for the web
  wasm install            Install dependencies required to build the WASM target
  wasm test               Run the WASM unit tests with wasm-bindgen-test-runner
  web check               Ensure Web Client is building without error
  web install             Install dependencies required to build and run Web Client
  web build               Build the Web Client
  web run                 Run SvelteKit-based standalone Web Client
  web install-replay      Install dependencies for the Replay Web Client
  web build-replay        Build the Replay Web Client
  web check-replay        Ensure Replay Web Client builds without error
  web run-replay          Run the Replay Web Client dev server
  ffi install             Install all requirements for ffi tasks
  ffi build [--release]   Build DLL for FFI (default is debug)
  ffi bindings [--skip-dotnet-build]            
                          Generate C# bindings for FFI, optionally skipping the .NET build
";

pub fn print_help() {
    println!("{HELP}");
}

pub struct Args {
    pub verbose: bool,
    pub action: Action,
}

pub enum ListFormat {
    Human,
    GithubMatrix,
}

pub enum TestGroup {
    Base,
    Workspace,
    ActiveX,
    FeatureVariants,
    PackageVariants,
    TestsuiteVariants,
}

impl core::str::FromStr for TestGroup {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> anyhow::Result<Self> {
        match value {
            "base" => Ok(Self::Base),
            "workspace" => Ok(Self::Workspace),
            "activex" => Ok(Self::ActiveX),
            "feature-variants" => Ok(Self::FeatureVariants),
            "package-variants" => Ok(Self::PackageVariants),
            "testsuite-variants" => Ok(Self::TestsuiteVariants),
            other => anyhow::bail!("unknown test group: {other}"),
        }
    }
}

impl ListFormat {
    pub const DEFAULT: Self = Self::Human;
}

impl core::str::FromStr for ListFormat {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> anyhow::Result<Self> {
        match value {
            "human" => Ok(Self::Human),
            "github-matrix" => Ok(Self::GithubMatrix),
            other => anyhow::bail!("unknown --format value: {other}"),
        }
    }
}

pub enum Action {
    ShowHelp,
    Bootstrap,
    BenchCorpusFetch,
    BenchCorpusList,
    CheckFmt,
    CheckLints,
    CheckLocks,
    CheckDependencies,
    CheckCaptures,
    CheckMinimalVersions,
    CheckTestInventory,
    CheckTestSettings {
        base: String,
        head: String,
    },
    CheckTests {
        no_run: bool,
        group: Option<TestGroup>,
    },
    CheckTypos,
    CheckFeatures {
        case: Option<String>,
        list: bool,
        format: ListFormat,
    },
    CheckInstall,
    Ci,
    Clean,
    PrCheckMessage {
        event_file: Option<std::path::PathBuf>,
    },
    ReleaseInstall,
    ReleasePrepare {
        pr_body: Option<std::path::PathBuf>,
        semver_checks: bool,
        breaking: Vec<String>,
    },
    ReleasePublish {
        dry_run: bool,
    },
    ReleaseTag {
        dry_run: bool,
    },
    ReleaseCheckPublicDeps {
        fix: bool,
    },
    FuzzCorpusFetch,
    FuzzCorpusMin {
        target: Option<String>,
    },
    FuzzCorpusPush,
    FuzzCoverage {
        target: Option<String>,
    },
    FuzzInstall,
    FuzzList {
        format: ListFormat,
    },
    FuzzRun {
        duration: Option<u32>,
        target: Option<String>,
    },
    BenchRfxDecode {
        filter: Option<String>,
        save_baseline: Option<String>,
        baseline: Option<String>,
    },
    BenchRfxDecodeWasm {
        simd: bool,
    },
    WasmCheck,
    WasmInstall,
    WasmTest,
    WebCheck,
    WebInstall,
    WebBuild,
    WebRun,
    WebBuildReplay,
    WebInstallReplay,
    WebCheckReplay,
    WebRunReplay,
    FfiInstall,
    FfiBuildDll {
        release: bool,
    },
    FfiBuildBindings {
        skip_dotnet_build: bool,
    },
}

pub fn parse_args() -> anyhow::Result<Args> {
    let mut args = pico_args::Arguments::from_env();

    let action = if args.contains(["-h", "--help"]) {
        Action::ShowHelp
    } else {
        match args.subcommand()?.as_deref() {
            Some("bootstrap") => Action::Bootstrap,
            Some("bench") => match args.subcommand()?.as_deref() {
                Some("corpus-fetch") => Action::BenchCorpusFetch,
                Some("corpus-list") => Action::BenchCorpusList,
                Some("rfx-decode") => Action::BenchRfxDecode {
                    filter: args.opt_value_from_str("--filter")?,
                    save_baseline: args.opt_value_from_str("--save-baseline")?,
                    baseline: args.opt_value_from_str("--baseline")?,
                },
                Some("rfx-decode-wasm") => Action::BenchRfxDecodeWasm {
                    simd: args.contains("--simd"),
                },
                Some(unknown) => anyhow::bail!("unknown bench action: {unknown}"),
                None => Action::ShowHelp,
            },
            Some("check") => match args.subcommand()?.as_deref() {
                Some("fmt") => Action::CheckFmt,
                Some("lints") => Action::CheckLints,
                Some("locks") => Action::CheckLocks,
                Some("dependencies") => Action::CheckDependencies,
                Some("captures") => Action::CheckCaptures,
                Some("minimal-versions") => Action::CheckMinimalVersions,
                Some("test-inventory") => Action::CheckTestInventory,
                Some("test-settings") => Action::CheckTestSettings {
                    base: args.value_from_str("--base")?,
                    head: args.value_from_str("--head")?,
                },
                Some("tests") => Action::CheckTests {
                    no_run: args.contains("--no-run"),
                    group: args.opt_value_from_str("--group")?,
                },
                Some("typos") => Action::CheckTypos,
                Some("features") => Action::CheckFeatures {
                    case: args.opt_value_from_str("--case")?,
                    list: args.contains("--list"),
                    format: args.opt_value_from_str("--format")?.unwrap_or(ListFormat::DEFAULT),
                },
                Some("install") => Action::CheckInstall,
                Some(unknown) => anyhow::bail!("unknown check action: {unknown}"),
                None => Action::ShowHelp,
            },
            Some("ci") => Action::Ci,
            Some("clean") => Action::Clean,
            Some("pr") => match args.subcommand()?.as_deref() {
                Some("check-message") => Action::PrCheckMessage {
                    event_file: args.opt_value_from_str("--event-file")?,
                },
                Some(unknown) => anyhow::bail!("unknown pr action: {unknown}"),
                None => Action::ShowHelp,
            },
            Some("release") => match args.subcommand()?.as_deref() {
                Some("install") => Action::ReleaseInstall,
                Some("prepare") => Action::ReleasePrepare {
                    pr_body: args.opt_value_from_str("--pr-body")?,
                    semver_checks: !args.contains("--no-semver-checks"),
                    breaking: args.values_from_str("--breaking")?,
                },
                Some("publish") => Action::ReleasePublish {
                    dry_run: args.contains("--dry-run"),
                },
                Some("tag") => Action::ReleaseTag {
                    dry_run: args.contains("--dry-run"),
                },
                Some("check-public-deps") => Action::ReleaseCheckPublicDeps {
                    fix: args.contains("--fix"),
                },
                Some(unknown) => anyhow::bail!("unknown release action: {unknown}"),
                None => Action::ShowHelp,
            },
            Some("fuzz") => match args.subcommand()?.as_deref() {
                Some("corpus-fetch") => Action::FuzzCorpusFetch,
                Some("corpus-min") => Action::FuzzCorpusMin {
                    target: args.opt_value_from_str("--target")?,
                },
                Some("corpus-push") => Action::FuzzCorpusPush,
                Some("coverage") => Action::FuzzCoverage {
                    target: args.opt_value_from_str("--target")?,
                },
                Some("install") => Action::FuzzInstall,
                Some("list") => Action::FuzzList {
                    format: args.opt_value_from_str("--format")?.unwrap_or(ListFormat::DEFAULT),
                },
                Some("run") => Action::FuzzRun {
                    duration: args.opt_value_from_str("--duration")?,
                    target: args.opt_value_from_str("--target")?,
                },
                None => Action::FuzzRun {
                    duration: None,
                    target: None,
                },
                Some(unknown) => anyhow::bail!("unknown fuzz action: {unknown}"),
            },
            Some("wasm") => match args.subcommand()?.as_deref() {
                Some("check") => Action::WasmCheck,
                Some("install") => Action::WasmInstall,
                Some("test") => Action::WasmTest,
                Some(unknown) => anyhow::bail!("unknown wasm action: {unknown}"),
                None => Action::ShowHelp,
            },
            Some("web") => match args.subcommand()?.as_deref() {
                Some("check") => Action::WebCheck,
                Some("install") => Action::WebInstall,
                Some("build") => Action::WebBuild,
                Some("run") => Action::WebRun,
                Some("build-replay") => Action::WebBuildReplay,
                Some("install-replay") => Action::WebInstallReplay,
                Some("check-replay") => Action::WebCheckReplay,
                Some("run-replay") => Action::WebRunReplay,
                Some(unknown) => anyhow::bail!("unknown web action: {unknown}"),
                None => Action::ShowHelp,
            },
            Some("ffi") => match args.subcommand()?.as_deref() {
                Some("install") => Action::FfiInstall,
                Some("build") => Action::FfiBuildDll {
                    release: args.contains("--release"),
                },
                Some("bindings") => Action::FfiBuildBindings {
                    skip_dotnet_build: args.contains("--skip-dotnet-build"),
                },
                Some(unknown) => anyhow::bail!("unknown ffi action: {unknown}"),
                None => Action::ShowHelp,
            },
            None | Some(_) => Action::ShowHelp,
        }
    };

    let verbose = args.contains(["-v", "--verbose"]);

    Ok(Args { verbose, action })
}
