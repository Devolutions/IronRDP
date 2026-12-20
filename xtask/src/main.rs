#![allow(clippy::print_stdout)]
#![allow(clippy::print_stderr)]
#![allow(unreachable_pub)]

mod macros;

mod bench;
mod bin_install;
mod bin_version;
mod check;
mod clean;
mod cli;
mod features;
mod ffi;
mod fuzz;
mod pr;
mod prelude;
mod release;
mod section;
mod sorted_feature_arrays;
mod test_inventory;
mod wasm;
mod web;

use anyhow::Context as _;
use std::path::{Path, PathBuf};
use tinyjson::JsonValue;
use xshell::{Shell, cmd};

use crate::cli::Action;
use crate::macros::trace;

#[cfg(target_os = "windows")]
pub const LOCAL_CARGO_ROOT: &str = ".cargo\\local_root\\";
#[cfg(not(target_os = "windows"))]
pub const LOCAL_CARGO_ROOT: &str = ".cargo/local_root/";

#[cfg(target_os = "windows")]
const NPM: &str = "npm.cmd";
#[cfg(not(target_os = "windows"))]
const NPM: &str = "npm";

pub const CARGO: &str = env!("CARGO");

pub const WASM_PACKAGES: &[&str] = &["ironrdp-web"];

fn main() -> anyhow::Result<()> {
    let args = match cli::parse_args() {
        Ok(args) => args,
        Err(e) => {
            cli::print_help();
            return Err(e);
        }
    };

    set_verbose(args.verbose);

    let sh = new_shell()?;

    match args.action {
        Action::ShowHelp => cli::print_help(),
        Action::Bootstrap => {
            check::install(&sh)?;
            fuzz::install(&sh)?;
            wasm::install(&sh)?;
            web::install(&sh)?;

            if is_verbose() {
                list_files(&sh, local_bin())?;
            }
        }
        Action::BenchCorpusFetch => bench::corpus(&sh, "fetch")?,
        Action::BenchCorpusList => bench::corpus(&sh, "list")?,
        Action::CheckFmt => check::fmt(&sh)?,
        Action::CheckLints => check::lints(&sh)?,
        Action::CheckLocks => check::lock_files(&sh)?,
        Action::CheckDependencies => check::dependencies(&sh)?,
        Action::CheckCaptures => check::capture_files(&sh)?,
        Action::CheckMinimalVersions => check::minimal_versions(&sh)?,
        Action::CheckTestInventory => test_inventory::report(&sh)?,
        Action::CheckTestSettings { base, head } => check::test_settings(&sh, &base, &head)?,
        Action::CheckTests { no_run, group } => {
            if no_run {
                anyhow::ensure!(group.is_none(), "--group cannot be combined with --no-run");
                check::tests_compile(&sh)?;
            } else {
                match group {
                    Some(cli::TestGroup::Base) => check::tests_run_base(&sh)?,
                    Some(cli::TestGroup::Workspace) => check::tests_run_workspace(&sh)?,
                    Some(cli::TestGroup::ActiveX) => check::tests_run_activex(&sh)?,
                    Some(cli::TestGroup::FeatureVariants) => check::tests_run_feature_variants(&sh)?,
                    Some(cli::TestGroup::PackageVariants) => check::tests_run_package_variants(&sh)?,
                    Some(cli::TestGroup::TestsuiteVariants) => check::tests_run_testsuite_variants(&sh)?,
                    None => check::tests_run(&sh)?,
                }
            }
        }
        Action::CheckTypos => {
            check::typos(&sh)?;
        }
        Action::CheckFeatures { case, list, format } => {
            if list {
                match format {
                    cli::ListFormat::Human => features::list_human()?,
                    cli::ListFormat::GithubMatrix => features::list_github_matrix()?,
                }
            } else if let Some(case_name) = case {
                features::run_case(&sh, &case_name)?;
            } else {
                features::run_all(&sh)?;
            }
        }
        Action::CheckInstall => {
            check::install(&sh)?;
        }
        Action::Ci => {
            check::fmt(&sh)?;
            check::typos(&sh)?;
            check::tests_run(&sh)?;
            check::lints(&sh)?;
            features::run_all(&sh)?;
            check::dependencies(&sh)?;
            check::capture_files(&sh)?;
            check::minimal_versions(&sh)?;
            wasm::check(&sh)?;
            fuzz::run(&sh, None, None)?;
            web::install(&sh)?;
            web::check(&sh)?;
            check::lock_files(&sh)?;
        }
        Action::Clean => clean::workspace(&sh)?,
        Action::PrCheckMessage { event_file } => pr::check_message(event_file.as_deref())?,
        Action::ReleaseInstall => release::install(&sh)?,
        Action::ReleasePrepare {
            pr_body,
            semver_checks,
            breaking,
        } => release::prepare(
            &sh,
            &release::PrepareOptions {
                pr_body,
                semver_checks,
                breaking,
            },
        )?,
        Action::ReleasePublish { dry_run } => release::publish(&sh, dry_run)?,
        Action::ReleaseTag { dry_run } => release::tag(&sh, dry_run)?,
        Action::ReleaseCheckPublicDeps { fix } => release::check_public_deps(&sh, fix)?,
        Action::FuzzCorpusFetch => fuzz::corpus_fetch(&sh)?,
        Action::FuzzCorpusMin { target } => fuzz::corpus_minify(&sh, target)?,
        Action::FuzzCorpusPush => fuzz::corpus_push(&sh)?,
        Action::FuzzCoverage { target } => fuzz::coverage(&sh, target)?,
        Action::FuzzInstall => fuzz::install(&sh)?,
        Action::FuzzList { format } => match format {
            cli::ListFormat::Human => fuzz::list_human()?,
            cli::ListFormat::GithubMatrix => fuzz::list_github_matrix()?,
        },
        Action::FuzzRun { duration, target } => fuzz::run(&sh, duration, target)?,
        Action::BenchRfxDecode {
            filter,
            save_baseline,
            baseline,
        } => {
            let args = filter
                .into_iter()
                .chain(
                    save_baseline
                        .into_iter()
                        .flat_map(|name| ["--save-baseline".to_owned(), name]),
                )
                .chain(baseline.into_iter().flat_map(|name| ["--baseline".to_owned(), name]))
                .collect();
            bench::rfx_decode(&sh, args)?
        }
        Action::BenchRfxDecodeWasm { simd } => bench::rfx_decode_wasm(&sh, simd)?,
        Action::WasmCheck => wasm::check(&sh)?,
        Action::WasmInstall => wasm::install(&sh)?,
        Action::WasmTest => wasm::test(&sh)?,
        Action::WebCheck => web::check(&sh)?,
        Action::WebBuild => web::build(&sh, false)?,
        Action::WebInstall => web::install(&sh)?,
        Action::WebRun => web::run(&sh)?,
        Action::WebBuildReplay => web::build_replay(&sh, false)?,
        Action::WebInstallReplay => web::install_replay(&sh)?,
        Action::WebCheckReplay => web::check_replay(&sh)?,
        Action::WebRunReplay => web::run_replay(&sh)?,
        Action::FfiInstall => ffi::install(&sh)?,
        Action::FfiBuildDll { release } => ffi::build_dynamic_lib(&sh, release)?,
        Action::FfiBuildBindings { skip_dotnet_build } => ffi::build_bindings(&sh, skip_dotnet_build)?,
    }

    Ok(())
}

fn new_shell() -> anyhow::Result<Shell> {
    let sh = Shell::new()?;

    sh.change_dir(project_root());
    create_folders(&sh)?;
    update_env_path(&sh)?;

    Ok(sh)
}

fn project_root() -> PathBuf {
    Path::new(&env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(1)
        .expect("failed to retrieve project root path")
        .to_path_buf()
}

fn update_env_path(sh: &Shell) -> anyhow::Result<()> {
    use anyhow::Context as _;

    let original_path = sh.var_os("PATH").context("PATH variable")?;

    let paths_to_add = vec![sh.current_dir().join(local_bin())];

    let mut new_path = std::ffi::OsString::new();

    for path in paths_to_add {
        trace!("Add {} to PATH", path.display());
        new_path.push(path.as_os_str());

        #[cfg(target_os = "windows")]
        new_path.push(";");
        #[cfg(not(target_os = "windows"))]
        new_path.push(":");
    }

    new_path.push(original_path);
    trace!("New PATH: {}", new_path.to_string_lossy());

    sh.set_var("PATH", new_path);

    Ok(())
}

fn create_folders(sh: &Shell) -> anyhow::Result<()> {
    use anyhow::Context as _;

    sh.create_dir(LOCAL_CARGO_ROOT)
        .context(format!("create directory: {LOCAL_CARGO_ROOT}"))?;

    let local_bin = local_bin();
    sh.create_dir(&local_bin)
        .context(format!("create directory: {}", local_bin.display()))?;

    Ok(())
}

pub fn local_cargo_root() -> PathBuf {
    PathBuf::from(LOCAL_CARGO_ROOT)
}

pub fn local_bin() -> PathBuf {
    let mut path = local_cargo_root();
    path.push("bin");
    path
}

fn cargo_metadata(sh: &Shell) -> anyhow::Result<JsonValue> {
    let metadata = cmd!(sh, "{CARGO} metadata --format-version 1 --no-deps").read()?;
    metadata.parse().context("parse cargo metadata")
}

fn target_directory(sh: &Shell) -> anyhow::Result<PathBuf> {
    let metadata = cargo_metadata(sh)?;

    let directory: &String = metadata["target_directory"]
        .get()
        .context("cargo metadata has no target_directory")?;

    Ok(PathBuf::from(directory))
}

static VERBOSE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn set_verbose(value: bool) {
    VERBOSE.store(value, core::sync::atomic::Ordering::Release);
}

pub fn is_verbose() -> bool {
    VERBOSE.load(core::sync::atomic::Ordering::Acquire)
}

pub fn list_files(sh: &Shell, path: impl AsRef<Path>) -> anyhow::Result<()> {
    let path = path.as_ref();

    eprintln!("Listing folder {}:", path.display());

    for file in sh.read_dir(path)? {
        eprintln!("- {}", file.display());
    }

    Ok(())
}
