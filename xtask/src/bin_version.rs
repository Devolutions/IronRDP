// We pin the binaries to specific versions so we use the same artifact everywhere.
// Hash of this file is used in CI for caching.

use crate::bin_install::CargoPackage;

pub const CARGO_FUZZ: CargoPackage = CargoPackage::new("cargo-fuzz", "0.13.2");
pub const CARGO_HACK: CargoPackage = CargoPackage::new("cargo-hack", "0.6.45");
pub const CARGO_MINIMAL_VERSIONS: CargoPackage = CargoPackage::new("cargo-minimal-versions", "0.1.40");
pub const WASM_PACK: CargoPackage = CargoPackage::new("wasm-pack", "0.15.0");
// Matches the exact wasm-bindgen requirement of crates/ironrdp-web and the version in Cargo.lock, which a test checks:
// the test runner rejects a wasm-bindgen library of another version.
pub const WASM_BINDGEN_CLI: CargoPackage =
    CargoPackage::new("wasm-bindgen-cli", "0.2.129").with_binary_name("wasm-bindgen-test-runner");
// Matches CARGO_SEMVER_CHECKS_VERSION in .github/workflows/pr-automation.yml, which a test checks, so that release preparation and PR risk labels judge API changes alike.
pub const CARGO_SEMVER_CHECKS: CargoPackage = CargoPackage::new("cargo-semver-checks", "0.52.0");
pub const GIT_CLIFF: CargoPackage = CargoPackage::new("git-cliff", "2.14.2");
pub const TYPOS_CLI: CargoPackage = CargoPackage::new("typos-cli", "1.48.0").with_binary_name("typos");
pub const DIPLOMAT_TOOL: CargoPackage = CargoPackage::new("diplomat-tool", "0.17.0").with_git_tag(
    "https://github.com/Devolutions/diplomat",
    "0.17.0-devo.3",
    "1.96.0",
);

pub const WABT_VERSION: &str = "1.0.41";
pub const NIGHTLY_TOOLCHAIN: &str = "nightly-2026-03-05";

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: reference .github/workflows/pr-automation.yml `CARGO_SEMVER_CHECKS_VERSION`, the version PR risk labels use
    #[test]
    fn semver_checks_pin_matches_the_pr_automation() {
        let workflow = include_str!("../../.github/workflows/pr-automation.yml");
        let pin = format!("CARGO_SEMVER_CHECKS_VERSION: \"{}\"", CARGO_SEMVER_CHECKS.version);

        assert!(
            workflow.contains(&pin),
            "pr-automation.yml does not pin cargo-semver-checks {}",
            CARGO_SEMVER_CHECKS.version
        );
    }

    // oracle: regression Devolutions/IronRDP#2712, where `cargo update` took wasm-bindgen past the test runner's version
    #[test]
    fn wasm_bindgen_library_matches_the_test_runner() {
        let version = WASM_BINDGEN_CLI.version;
        let manifest = include_str!("../../crates/ironrdp-web/Cargo.toml");
        let lockfile = include_str!("../../Cargo.lock").replace("\r\n", "\n");

        assert!(
            manifest.contains(&format!("wasm-bindgen = \"={version}\"")),
            "crates/ironrdp-web/Cargo.toml does not require exactly wasm-bindgen {version}"
        );
        assert!(
            lockfile.contains(&format!("name = \"wasm-bindgen\"\nversion = \"{version}\"\n")),
            "Cargo.lock does not lock wasm-bindgen {version}"
        );
    }
}
