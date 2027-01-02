use crate::NPM;
use std::fs;

use crate::prelude::*;

const IRON_REMOTE_DESKTOP_PATH: &str = "./web-client/iron-remote-desktop";
const IRON_REMOTE_DESKTOP_RDP_PATH: &str = "./web-client/iron-remote-desktop-rdp";
const IRON_SVELTE_CLIENT_PATH: &str = "./web-client/iron-svelte-client";
const IRON_REPLAY_PLAYER_PATH: &str = "./web-client/iron-replay-player";
const IRON_REPLAY_PLAYER_WASM_PATH: &str = "./web-client/iron-replay-player-wasm";
const IRON_SVELTE_REPLAY_CLIENT_PATH: &str = "./web-client/iron-svelte-replay-client";
const IRONRDP_WEB_PATH: &str = "./crates/ironrdp-web";
const IRONRDP_WEB_PACKAGE_JS_PATH: &str = "./crates/ironrdp-web/pkg/ironrdp_web.js";
const IRONRDP_WEB_REPLAY_PATH: &str = "./crates/ironrdp-web-replay";
const IRONRDP_WEB_REPLAY_PACKAGE_JS_PATH: &str = "./crates/ironrdp-web-replay/pkg/ironrdp_web_replay.js";

/// Builds the web client for size, except for the crates below with their loops over pixels.
///
/// These settings are not in `RUSTFLAGS`, because an `opt-level` there overrides the profile of every crate.
const IRONRDP_WEB_RELEASE_CONFIG: &[&str] = &[
    "--config",
    r#"profile.release.opt-level="s""#,
    "--config",
    "profile.release.package.ironrdp-graphics.opt-level=3",
    "--config",
    "profile.release.package.ironrdp-egfx.opt-level=3",
    "--config",
    "profile.release.package.yuv.opt-level=3",
];

/// Patch wasm-pack's generated JS to use a Vite-compatible import for the `.wasm` file.
///
/// wasm-pack emits `new URL('<name>_bg.wasm', import.meta.url)`.
/// Vite cannot resolve this form at build time.
/// This helper replaces it with a static import that the bundler can handle.
fn patch_vite_wasm_url(js_path: &std::path::Path, wasm_filename: &str) -> anyhow::Result<()> {
    let content = fs::read_to_string(js_path)?;
    let import_line = format!("import wasmUrl from './{wasm_filename}?url';");
    let content = if content.contains(&import_line) {
        content
    } else {
        format!("{import_line}\n\n{content}")
    };
    let content = content.replace(&format!("new URL('{wasm_filename}', import.meta.url)"), "wasmUrl");
    fs::write(js_path, content)?;
    Ok(())
}

fn build_wasm_pack(
    sh: &Shell,
    crate_path: &str,
    wasm_pack_dev: bool,
    release_rustflags: &str,
    release_config: &[&str],
) -> anyhow::Result<()> {
    if wasm_pack_dev {
        run_cmd_in!(sh, crate_path, "wasm-pack build --dev --target web")?;
    } else {
        let _env_guard = sh.push_env("RUSTFLAGS", release_rustflags);
        run_cmd_in!(sh, crate_path, "wasm-pack build --target web -- {release_config...}")?;
    }

    Ok(())
}

pub fn install(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("WEB-INSTALL");

    run_cmd_in!(sh, IRON_REMOTE_DESKTOP_PATH, "{NPM} install")?;
    run_cmd_in!(sh, IRON_REMOTE_DESKTOP_RDP_PATH, "{NPM} install")?;
    run_cmd_in!(sh, IRON_SVELTE_CLIENT_PATH, "{NPM} install")?;

    cargo_install(sh, &WASM_PACK)?;

    Ok(())
}

pub fn check(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("WEB-CHECK");

    build(sh, true)?;

    run_cmd_in!(sh, IRONRDP_WEB_PATH, "wasm-pack test --node --lib --locked")?;

    // Exercise the public WASM API in Node with browser objects mocked by the tests.
    run_cmd_in!(
        sh,
        IRONRDP_WEB_PATH,
        "wasm-pack build --dev --target nodejs --out-dir ../../target/ironrdp-web-tests -- --locked"
    )?;
    cmd!(
        sh,
        "node --test crates/ironrdp-web/tests/websocket_protocols.cjs crates/ironrdp-web/tests/display_config.cjs crates/ironrdp-web/tests/credentials.cjs crates/ironrdp-web/tests/offscreen_canvas.cjs"
    )
    .run()?;

    run_cmd_in!(sh, IRON_REMOTE_DESKTOP_PATH, "{NPM} run check")?;
    run_cmd_in!(sh, IRON_REMOTE_DESKTOP_PATH, "{NPM} run lint")?;
    run_cmd_in!(sh, IRON_REMOTE_DESKTOP_PATH, "{NPM} run test")?;
    run_cmd_in!(sh, IRON_REMOTE_DESKTOP_RDP_PATH, "{NPM} run check")?;
    run_cmd_in!(sh, IRON_REMOTE_DESKTOP_RDP_PATH, "{NPM} run lint")?;
    run_cmd_in!(sh, IRON_REMOTE_DESKTOP_RDP_PATH, "{NPM} run test")?;
    run_cmd_in!(sh, IRON_SVELTE_CLIENT_PATH, "{NPM} run check")?;
    run_cmd_in!(sh, IRON_SVELTE_CLIENT_PATH, "{NPM} run lint")?;

    Ok(())
}

pub fn run(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("WEB-RUN");

    run_cmd_in!(sh, IRON_SVELTE_CLIENT_PATH, "{NPM} run dev-no-wasm")?;

    Ok(())
}

pub fn build(sh: &Shell, wasm_pack_dev: bool) -> anyhow::Result<()> {
    // UNTESTED: The flags hold no `opt-level`, which would override `IRONRDP_WEB_RELEASE_CONFIG` without an error.
    // No check in a pull request makes this release build.
    // When changing the flags or the settings, look for `opt-level=3` on these crates in the output of
    // `CARGO_TERM_VERBOSE=true cargo xtask web build`.
    build_wasm_pack(
        sh,
        IRONRDP_WEB_PATH,
        wasm_pack_dev,
        "-Ctarget-feature=+simd128,+bulk-memory --cfg getrandom_backend=\"wasm_js\" -Ccodegen-units=1 -Cllvm-args=-enable-dfa-jump-thread",
        IRONRDP_WEB_RELEASE_CONFIG,
    )?;

    let ironrdp_web_js_file_path = sh.current_dir().join(IRONRDP_WEB_PACKAGE_JS_PATH);
    patch_vite_wasm_url(&ironrdp_web_js_file_path, "ironrdp_web_bg.wasm")?;

    run_cmd_in!(sh, IRON_SVELTE_CLIENT_PATH, "{NPM} run build-no-wasm")?;

    Ok(())
}

pub fn build_replay(sh: &Shell, wasm_pack_dev: bool) -> anyhow::Result<()> {
    let _s = Section::new("WEB-BUILD-REPLAY");

    build_wasm_pack(
        sh,
        IRONRDP_WEB_REPLAY_PATH,
        wasm_pack_dev,
        "-Ctarget-feature=+simd128,+bulk-memory --cfg getrandom_backend=\"wasm_js\"",
        &[],
    )?;

    let js_path = sh.current_dir().join(IRONRDP_WEB_REPLAY_PACKAGE_JS_PATH);
    patch_vite_wasm_url(&js_path, "ironrdp_web_replay_bg.wasm")?;

    // The demo pre-build builds both libraries before the demo app.
    run_cmd_in!(sh, IRON_SVELTE_REPLAY_CLIENT_PATH, "{NPM} run build-no-wasm")?;

    Ok(())
}

pub fn install_replay(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("WEB-INSTALL-REPLAY");

    run_cmd_in!(sh, IRON_REPLAY_PLAYER_PATH, "{NPM} install")?;
    run_cmd_in!(sh, IRON_REPLAY_PLAYER_WASM_PATH, "{NPM} install")?;
    run_cmd_in!(sh, IRON_SVELTE_REPLAY_CLIENT_PATH, "{NPM} install")?;

    cargo_install(sh, &WASM_PACK)?;

    Ok(())
}

pub fn check_replay(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("WEB-CHECK-REPLAY");

    build_replay(sh, true)?;

    run_cmd_in!(sh, IRON_REPLAY_PLAYER_PATH, "{NPM} run check")?;
    run_cmd_in!(sh, IRON_REPLAY_PLAYER_PATH, "{NPM} run lint")?;
    run_cmd_in!(sh, IRON_REPLAY_PLAYER_PATH, "{NPM} run test")?;
    run_cmd_in!(sh, IRON_REPLAY_PLAYER_WASM_PATH, "{NPM} run check")?;
    run_cmd_in!(sh, IRON_REPLAY_PLAYER_WASM_PATH, "{NPM} run lint")?;
    run_cmd_in!(sh, IRON_SVELTE_REPLAY_CLIENT_PATH, "{NPM} run check")?;
    run_cmd_in!(sh, IRON_SVELTE_REPLAY_CLIENT_PATH, "{NPM} run lint")?;

    Ok(())
}

pub fn run_replay(sh: &Shell) -> anyhow::Result<()> {
    let _s = Section::new("WEB-RUN-REPLAY");

    run_cmd_in!(sh, IRON_SVELTE_REPLAY_CLIENT_PATH, "{NPM} run dev-no-wasm")?;

    Ok(())
}
