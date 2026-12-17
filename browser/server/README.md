# CEF browser over IronRDP

A native CEF browser server with a Rust-drawn address bar and tabs.
CEF software view and popup paints go directly into Rust-owned BGRA surfaces, then through `ironrdp-server` to an RDP client.
No desktop capture, local browser window, CDP screencast, or HTML-based privileged toolbar is involved.

This is a local rendering and interaction prototype, **not a production RBI isolation boundary**.
It does not include containers, Devolutions Gateway, or RDM integration.

## Build

Use the repository's Rust toolchain, CMake, Ninja, and Python 3.9 or later.
Build on the intended operating system: `package-cef` is a native-host packager, not a cross-packager.
macOS needs the Xcode command-line tools; Windows needs the MSVC C++ build tools and Windows SDK; Linux needs a C++ toolchain and CEF's X11, GTK, NSS, GBM, and ALSA runtime libraries.
The package has its own Cargo workspace and lockfile, so root-workspace builds do not build or download CEF.
The pinned `tauri-apps/cef-rs` revision is `da1a10e485f12e3dd8af978bdfdfe1af0f850057`, using CEF `158.1.0+158.0.7`.
Building the native feature downloads a large CEF distribution and compiles its wrapper.
The default `package-cef` command uses stock CEF.
The server requires patched CEF even when CLIPRDR redirection is disabled; it rejects stock CEF at browser startup.
The patches are in `browser/server/patches`:

| Patch | Tree | Purpose |
| --- | --- | --- |
| `isolated-clipboard.patch` | CEF | Process-private clipboard and its C API, including pasted files |
| `remote-devices-cef.patch` | CEF, after the clipboard patch | C API for remote camera, microphone, WebAuthn, and passkey autofill |
| `remote-devices-chromium.patch` | Chromium | Embedder-fed capture devices, WebAuthn authenticator, permission prompts on a headless screen, and off-UI-thread loopback worker teardown |
| `in-process-audio-shutdown.patch` | Chromium | Stops the in-process audio service before its `AudioManager` |
| `missing-build-deps.patch` | Chromium | Declares the generated headers CEF's views patch makes `contents_web_view` include, so cached builds cannot compile it first |
| `disable-chromium-shutdown-signals.patch` | Chromium, POSIX only | Lets Rust own shutdown cleanup |

Patched CEF builds are published as [cef-distro releases](https://github.com/Devolutions/cef-distro/releases): CEF's standard minimal binary distribution per target, with its manifest, SBOM and `SHA256SUMS`.
`browser/server/cef-distro.json` names the release this revision uses.
`browser/server/fetch-cef.ps1` downloads it for the build host (or `-Target linux-x64`, `linux-arm64`, `windows-x64`, `windows-arm64`, `macos-x64` or `macos-arm64`), checks it against the manifest and `SHA256SUMS`, imports it with the `export-cef-dir` tool of the pinned cef-rs revision, and prints the `CEF_PATH` directory under `browser/server/dependencies/cef`:

```powershell
$env:CEF_PATH = ./browser/server/fetch-cef.ps1
```

```sh
export CEF_PATH="$(pwsh browser/server/fetch-cef.ps1)"
```

A stock CEF distribution has the same file name as a patched one, so the script caches by release and checksum; never reuse a `CEF_PATH` across releases by name.
A cef-rs revision older than the release's CEF version rejects the directory and silently falls back to stock CEF, so move the cef-rs pin and `cef-distro.json` together.
To try patches before they are released, build them in cef-distro without publishing and pass the build's run ID instead: `fetch-cef.ps1 -RunId <run>` downloads that run's `candidate-<target>` with the GitHub CLI, checks it against its own manifest and `SHA256SUMS`, and imports it under `dependencies/cef/run-<run>`.
A candidate has not been through the release's native checks, so pin `cef-distro.json` only to a published release.
`v156.0.31` predates this format and publishes a ready `CEF_PATH` (`cef-156.0.31-<target>.tar.gz`), which the script extracts as is.
The packager copies only regular files, so the distribution framework must not use symlinked `Versions` directories.

The **CEF browser** workflow (`.github/workflows/cef-browser.yml`) builds the Windows x64 bundle against the pinned release and runs the browser suites with `browser/server/testing/run-suites.ps1`; dispatch it with another `release` to check a new cef-distro release before moving `cef-distro.json` to it, or with a cef-distro build `run` to check that run's unpublished windows-x64 candidate.
cef-distro does not run these suites itself.
Every suite passes on Windows x64 and on Linux x64 (Ubuntu 24.04 under WSL); macOS ARM64 was validated by hand.

Run commands from the repository root.
If CMake or Ninja is missing, install them locally on macOS or Linux:

```sh
python3 -m venv browser/server/dependencies/build-tools
browser/server/dependencies/build-tools/bin/pip install cmake ninja
export PATH="$PWD/browser/server/dependencies/build-tools/bin:$PATH"
```

On Windows, use the virtual environment's `Scripts` directory instead:

```powershell
py -m venv browser/server/dependencies/build-tools
.\browser\server\dependencies\build-tools\Scripts\python.exe -m pip install cmake ninja
$env:PATH = "$PWD\browser\server\dependencies\build-tools\Scripts;$env:PATH"
```

Build the application bundle and the test client:

```sh
cargo run --locked --manifest-path browser/server/Cargo.toml --features bundle --bin package-cef
cargo build --locked -p ironrdp-agent
```

The packager uses the matching upstream CEF packaging API.
The packager writes to `browser/server/artifacts/bundle` unless given another folder, and packages a debug build; pass `--release` after `--` for an optimized one, as a release would ship.
Run the packaged executable so CEF can find its libraries, resources, locales, and subprocess entry point:

| Platform | Executable under `browser/server/artifacts/bundle/` | Native validation |
| --- | --- | --- |
| macOS | `devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server` | Apple Silicon build, real-agent acceptance, and private clipboard E2E |
| Linux | `devolutions-browser-server` | x64 browser suites (Ubuntu 24.04 under WSL) and Debian ARM64 VM browsing |
| Windows | `devolutions-browser-server.exe` | x64 browser suites, and ARM64 cross-build and browsing/download acceptance |

The macOS server is a background agent and does not appear in the Dock.
Its development bundle is not sealed: `codesign --verify` and Gatekeeper assessment fail, although the linker-signed executable runs locally.
Signing, notarization, and sandbox behavior under a properly signed bundle are not verified.

On Windows, the packager pairs CEF's console sandbox bootstrap with `devolutions-browser-server.dll` (the `ironrdp_browser` library, renamed to match the executable), which exports `RunConsoleMain`.
The bootstrap handles both the browser and child processes and passes its sandbox context into CEF.
Do not substitute the bare Cargo binary or remove the sandbox to bypass a launch failure.
The Windows ARM64 test used a manually assembled bundle; native packaging and other Windows architectures remain unverified.
Windows binaries need the [Visual C++ runtime][vc-redist] for the target architecture.
The tested bundle supplied `VCRUNTIME140.dll` alongside the CEF executable.
The bootstrap changes its process's working directory, so the server rejects relative `--artifacts` and `--font` paths on Windows:

```powershell
$artifacts = Join-Path $PWD.Path "browser/server/artifacts/windows-run"
& .\browser\server\artifacts\bundle\devolutions-browser-server.exe --bind-addr 127.0.0.1:3399 --url https://devolutions.net/ --artifacts $artifacts
```

On Linux, install a TrueType font such as DejaVu Sans and run as a non-root user with a working Chromium sandbox.
The server selects the headless Ozone backend and loads its sibling helper, resources, locales, and libraries; the executables use an `$ORIGIN` library search path.
Run it without an X11 server or desktop session:

```sh
browser/server/artifacts/bundle/devolutions-browser-server \
  --bind-addr 127.0.0.1:3399 --url https://devolutions.net \
  --artifacts browser/server/artifacts/linux-run
```

Do not add `--no-sandbox` when user namespaces or sandbox installation are unavailable; fix the native runtime configuration instead.
The Windows and Linux runtime and packager type-check with `cef/dox`, which skips native CEF linking.
The browser chrome uses the system's UI font, or a TrueType file given with `--font`.

## Run

```sh
browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --bind-addr 127.0.0.1:3399 \
  --url https://example.com \
  --artifacts browser/server/artifacts/manual
```

Each run needs a fresh artifact directory; the server refuses one that holds an earlier run's files.
Without `--artifacts`, it creates a new directory in the temporary directory and logs where.
The server writes `server.addr`, `server.pem`, `server.password`, and `profile.path` there.
`--bind-addr 127.0.0.1:0` picks a free port, which `server.addr` records.
It creates a fresh browser profile shared by that run's tabs; disconnecting preserves the running browser, while restarting creates a different profile.
`--profile-dir DIR` (`IRONRDP_BROWSER_PROFILE_DIR`) keeps the browser profile in `DIR` instead: cookies, including session cookies, site storage, history, site permissions and cache survive restarts.
One server uses a profile at a time; it holds `ironrdp-browser.lock` in the profile while it runs and names its artifact directory in `ironrdp-browser.host.json`, so a second server on the same profile fails at once and a client can find the first.
Downloads, uploads, prints and clipboard files are still staged in the run's temporary profile.
`--local-pipe NAME` (`IRONRDP_BROWSER_LOCAL_PIPE`) accepts connections on the named pipe `\\.\pipe\NAME` on Windows, or the Unix socket at path `NAME` elsewhere, instead of `--bind-addr`, and records it in `server.pipe`.
Only the user running the server can open it, and the Windows pipe refuses remote clients; TLS and NLA still run inside it.
The [browser client](../client/README.md) starts the server this way for its local profiles.
Use **Ctrl-C** for orderly shutdown and profile removal, or `--exit-after-seconds N` for a bounded run.
Unix also accepts SIGINT; the Windows console bootstrap also accepts Ctrl-Break.
Clients that support RDP error reporting receive a server-shutdown reason before disconnecting; others may report an unexpected disconnect.
A startup SIGINT is deferred until CEF initializes.
The startup mask assumes native library initializers do not leave a SIGINT-unblocked thread running before `main`.
On Windows, Ctrl-Break during CEF initialization can leave profile files locked until the browser process exits; the server reports a failure and leaves the remaining files in place.
The custom POSIX patch disables Chromium's own shutdown signal handler so Rust can close CEF and remove the profile on SIGINT.
An unpatched or stock CEF bundle may intercept POSIX shutdown signals before Rust cleanup.
macOS CEF teardown can also expire its Chromium watchdog before Rust removes the profile.
Once CEF has initialized, Unix SIGTERM shuts down like SIGINT. SIGTERM before then, crashes, stalled initialization or shutdown, and forced termination can leave a profile in the artifact directory; do not treat exit code zero alone as evidence of cleanup.
If CEF shutdown, a worker, or log preservation fails, the server logs and retains the profile.
A suspended CEF helper can outlive a successful server exit, so profile removal does not prove all helpers have stopped.

The listener binds to `127.0.0.1:3399` unless `--bind-addr` names another address, such as `0.0.0.0:3399` in a container; it rejects a second simultaneous client.
Clients must log on with NLA (CredSSP) before they get a session, so other users and processes that can reach the port cannot use the browser.
The user name is `browser` unless `--username` sets another.
The password comes from `--password-file` or the `IRONRDP_BROWSER_PASSWORD` environment variable, or else the server generates one for each run and writes it to `server.password` in the artifact directory (readable only by its owner on Unix; on Windows it inherits the directory's permissions, so keep the artifact directory private).
The server removes `IRONRDP_BROWSER_PASSWORD` from its environment at startup so CEF's child processes do not inherit it, but the variable stays visible wherever it was set, such as `docker inspect` and the server's `/proc/<pid>/environ`; prefer a password file, such as a mounted secret, where that matters.
The server issues rotated `MS-RDPBCGR` auto-reconnect cookies for active-session recovery.
It is not a production authorization boundary: expose the port only to clients you trust, for example by publishing a container's port on the host's loopback address (`-p 127.0.0.1:3399:3399`).

Every option can also come from an environment variable named after it: `IRONRDP_BROWSER_` followed by the option name in upper case with underscores, such as `IRONRDP_BROWSER_BIND_ADDR` for `--bind-addr` and `IRONRDP_BROWSER_ALLOW_MEDIA` for `--allow-media`.
A command-line option takes precedence over its variable.
Flags such as `IRONRDP_BROWSER_CLIPBOARD` read `1`/`0`, `true`/`false`, `yes`/`no` or `on`/`off`, and lists such as `IRONRDP_BROWSER_ALLOW_MEDIA` are comma-separated; `--help` lists every variable.
The redirections a client must also offer are on by default: clipboard, audio playback, downloads, uploads, printers and WebAuthn.
Turn one off with `--clipboard=false`, `--audio=false`, `--downloads=false`, `--uploads=false`, `--printers=false` or `--webauthn=false`, or its variable set to `0`.
Camera, microphone and location stay off until `--allow-media` or `--allow-location` names the websites that may use them, because a listed website gets them without a prompt.

A few options exist mainly for containers:

- `--artifacts-root DIR` (`IRONRDP_BROWSER_ARTIFACTS_ROOT`) creates a new `run-<unix seconds>-<random>` artifact directory inside `DIR` for each run, so a volume can outlive container restarts. Earlier runs' directories stay there; an orderly shutdown removes only their browser profiles.
- `--exit-on-disconnect` (`IRONRDP_BROWSER_EXIT_ON_DISCONNECT`) stops the server when a logged-on client disconnects, so each container serves one session; the client cannot auto-reconnect afterwards. A refused logon does not count.
- `--idle-timeout-seconds N` (`IRONRDP_BROWSER_IDLE_TIMEOUT_SECONDS`) stops the server once no client has been logged on for `N` seconds, counted from startup and from each disconnect.
- `--proxy-server` (`IRONRDP_BROWSER_PROXY_SERVER`) and `--proxy-bypass-list` (`IRONRDP_BROWSER_PROXY_BYPASS_LIST`) pass Chromium's proxy switches, such as `http://proxy:3128` and `localhost;*.internal.example`; CEF ignores `HTTP_PROXY` and similar variables, and proxies that ask for credentials are not supported.
- `--log-format json` (`IRONRDP_BROWSER_LOG_FORMAT`) writes the server's log lines on standard output as one JSON object per line; `RUST_LOG` sets the level. CEF writes its own errors to standard error and its full log to `cef.log` in the artifact directory. `RUST_LOG=info,frame_stats=debug` adds one line a second while frames flow, with paint, encode and acknowledgement rates and timings, for measuring what a client experiences.

`SIGTERM`, which `docker stop` sends, shuts the server down like `SIGINT` once CEF has initialized.

By default each run generates a self-signed TLS certificate for `localhost` and `127.0.0.1`, so a client such as mstsc warns about a new certificate on every run.
To present the same certificate every time, pass `--tls-cert` with a PEM certificate chain (leaf first) and `--tls-key` with the leaf's PEM private key (PKCS#8, PKCS#1 or SEC1); the server refuses a key that does not match the certificate.
Either way it writes the leaf certificate to `server.pem` in the artifact directory.
CredSSP binds the logon to the certificate's public key, so a client that skips certificate validation still cannot have its logon relayed to the server.
On Windows, this creates a self-signed RSA certificate for loopback connections and trusts it for the current user (Windows asks to confirm the new root certificate), after which mstsc connects to `localhost` or `127.0.0.1` without a certificate warning:

```powershell
$key = [System.Security.Cryptography.RSA]::Create(3072)
$request = [System.Security.Cryptography.X509Certificates.CertificateRequest]::new('CN=localhost', $key, 'SHA256', [System.Security.Cryptography.RSASignaturePadding]::Pkcs1)
$names = [System.Security.Cryptography.X509Certificates.SubjectAlternativeNameBuilder]::new()
$names.AddDnsName('localhost')
$names.AddIpAddress([ipaddress]'127.0.0.1')
$request.CertificateExtensions.Add($names.Build())
$usages = [System.Security.Cryptography.OidCollection]::new()
$null = $usages.Add([System.Security.Cryptography.Oid]::new('1.3.6.1.5.5.7.3.1')) # server authentication
$request.CertificateExtensions.Add([System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]::new($usages, $false))
$cert = $request.CreateSelfSigned([DateTimeOffset]::Now.AddDays(-1), [DateTimeOffset]::Now.AddYears(2))
Set-Content "$HOME\ironrdp-browser.crt" $cert.ExportCertificatePem()
Set-Content "$HOME\ironrdp-browser.key" $key.ExportPkcs8PrivateKeyPem()
Import-Certificate -FilePath "$HOME\ironrdp-browser.crt" -CertStoreLocation Cert:\CurrentUser\Root
```

Keep the key file private: anyone who can read it can impersonate the server to clients that trust the certificate.
The test runner computes the certificate's SHA-256 fingerprint independently and pins it in a dedicated agent certificate store.
It does not bypass certificate validation or modify the user's agent daemon.

The desktop starts at 1280x800.
Validated client desktop sizes and single-monitor resizes are supported from 320x240 through 3840x2160.
Clients resize the desktop with `MS-RDPEDISP` display control (RDP 8.1 dynamic resolution); a requested layout outside that range, or spanning several monitors, is fitted into it rather than refused.
When the client negotiates `MS-RDPEGFX`, desktop frames stream over the graphics pipeline as `AVC420` H.264 (via OpenH264; see `THIRD_PARTY_NOTICES`) or dirty-rectangle surface updates, falling back to baseline `MS-RDPBCGR` bitmaps otherwise.
Client `TS_TIME_ZONE_INFORMATION` overrides tab timezones through DevTools emulation, and negotiated `desktopScaleFactor` values adjust the base page zoom level and scale the browser chrome, which keeps at most half the desktop's height.
There are at most eight tabs.
Ctrl/Cmd+L, T, W, R, P, =/-, 0, and Tab select the address, create/close/reload tabs, export the active page to PDF, zoom in/out/reset, and cycle tabs; F5 and Alt+Left/Right navigate.
Mouse controls and single-finger toolbar taps provide the navigation and tab actions; reload becomes stop while a page loads.
The tab strip, toolbar, download bar and file panel are an Avalonia UI tree that rustolonia's Rust core draws in memory into the desktop rows they own, reporting the rectangles that changed.
Web content does not pass through it: CEF paints go to the tab surfaces and from there to the encoder.
Standard CSS cursors, toolbar hover states, and custom BGRA cursors (scaled within 32x32 baseline RDP limits) update the client pointer shape.
Multitouch and stylus/eraser pen contacts arrive over `MS-RDPEI` (with contact radii, rotation, and pressure) and cancel on channel close, tab switch, or disconnect.
Scancodes follow the keyboard layout the client names, using the Windows layout tables of `ironrdp-keyboard-layout`: pages see the client's `key`, `code` and `keyCode`, AltGr and dead keys compose characters, and Caps Lock and Num Lock follow the client's Synchronize events.
Unicode text input is supported; IME composition is not.
Pause arrives as Control and Num Lock, because the RDP server does not report the `E1` prefix.
The pinned macOS CEF build does not preserve the auto-repeat flag in synthetic key events.
On Linux ARM64, a test client that sends consecutive RDP key-downs produced DOM repeat events.
Windows repeat-flag delivery remains unverified with native CEF.

## Client-drawn chrome

Clients that open the NOW-BROWSER dynamic channel (`Devolutions::Now::Browser`) can draw the tab strip, toolbar and address field themselves, as Devolutions Browser does.
A client asks with the tab class's `NOW_BROWSER_CAP_TAB_CLIENT_CHROME` capability, and the server grants it unless started with `--client-chrome=false`.
The server then draws only the page into the whole remote desktop, sends every tab's state as it changes (`NOW_BROWSER_TAB_STATE_MSG` with the fields that changed, `NOW_BROWSER_TAB_CLOSED_MSG`), and acts on the client's tab commands: navigate, new tab, activate, close, back, forward, reload (also bypassing the cache), stop, print, duplicate, mute, zoom, exit fullscreen and page edits.
Tab states carry the load progress, the zoom the user chose, whether a tab plays sound or is muted, and the page's connection security with a summary of its certificate.
Home, move, save page, pin and reload crashed tab are not offered: new tabs open blank, the strip has a fixed order, and a crashed renderer ends the session.
Ctrl+L then reaches the page, as the client keeps the browser's shortcuts for its own chrome.
The tab class also carries, with or without client chrome, each tab's status text (`NOW_BROWSER_TAB_STATUS_TEXT_MSG`, such as a hovered link's target), find in page (the find and stop-finding commands, answered by `NOW_BROWSER_TAB_FIND_RESULT_MSG`), and the history behind the back and forward buttons (`NOW_BROWSER_TAB_HISTORY_REQ_MSG` and `_RSP_MSG`, and the go-to-history-entry command).
With `NOW_BROWSER_CAP_TAB_FULLSCREEN`, `NOW_BROWSER_TAB_FULLSCREEN_MSG` reports a page entering or leaving fullscreen, so the client can go fullscreen with it and send exit fullscreen when the user leaves.
A client with the download class's `NOW_BROWSER_CAP_DOWNLOAD_STATE` gets the downloads as `NOW_BROWSER_DOWNLOAD_STATE_MSG` and `NOW_BROWSER_DOWNLOAD_REMOVED_MSG`, waiting while the file panel asks where to save, and may pause, resume, cancel or remove them; the bottom bar then leaves them out.
HTTP and proxy sign-in (Basic, Digest and the other schemes CEF asks about) goes to a client with the prompt class's `NOW_BROWSER_CAP_PROMPT_HTTP_AUTH`, which answers with a user name and password; a failed attempt asks again with the failed flag.
Without such a client the server refuses the sign-in, as the bottom bar has no field for a password.
A client that does not open the channel, that does not ask for the capability, or whose channel closes keeps the chrome the server draws, so mstsc and other RDP clients work as before.
The bottom bar (downloads, saves, printing, passkey offers, the file panel, and prompts for clients that do not take them) stays in the remote desktop either way.
The tab strip and toolbar come from the `devolutions-browser-chrome` crate in `browser/chrome`, which the server and Devolutions Browser share, so both draw the same chrome.

## Public websites

Use `--url https://devolutions.net/` to browse the public site through the RDP client.
Manual acceptance covered its homepage, scrolling, Products menu, Remote Desktop Manager page, back/forward navigation, and independent tabs with normal HTTPS verification.
The Linux ARM64 VM also displayed the homepage through the agent with normal HTTPS verification.
These checks are separate from the deterministic suite: public website availability and content must not become test dependencies.

## Private clipboard

The custom CEF build provides an in-memory clipboard for each browser process.
The server installs it before browser startup, so page reads and writes never use the host clipboard.
Unless `--clipboard=false` turns it off, the CLIPRDR bridge redirects UTF-8 text, HTML, and PNG in both directions between the browser and RDP client.
Encoded representations and queued outbound clipboard responses are each capped at 16 MiB.
Client-copied files are fetched in bounded chunks and staged in the private browser profile for pages to paste.
The server omits source paths and accepts at most 32 files, 16 MiB per file, and 64 MiB total per server run.
Without RDP redirection, the private clipboard remains local to the browser process.
An RDP disconnect clears browser clipboard contents, bridge state, and staged client files before the listener accepts another client; queued clipboard events from that connection are discarded.
Stock CEF lacks the private API and is rejected at startup rather than falling back to the platform clipboard.
The macOS ARM64 end-to-end test covers all three formats, file paste and replacement, and an unchanged host pasteboard change count.
The private clipboard itself does not use X11 or a desktop clipboard service.
The patched Linux clipboard has not been tested without X11.

## Remote devices

The patched runtime never enumerates host cameras, microphones, or authenticators.
The server always starts CEF with `remote-media-capture`, which replaces capture devices with one camera and one microphone fed through the CEF C API.
It also passes `remote-webauthn`, which sends every Web Authentication ceremony and its request metadata to one embedder authenticator and suppresses Chromium's authenticator UI, and `remote-permission-prompts`, which lets the server answer permission prompts that Chromium would otherwise deny on Linux's headless screen.
The audio and video capture services run in the browser process so the embedder can feed them.
Echo cancellation stays in the renderer, and macOS camera frames use shared memory instead of IOSurfaces.

Active-tab browser audio playback goes to the client over `RDPSND` (`48 kHz` or `44.1 kHz` 16-bit PCM, capped at 32 unconfirmed waves).
CEF's loopback audio capturer mutes tab output in-process, and tabs stay muted with `--audio=false`, so pages never play through host speakers.
No website can use the redirected microphone and camera unless `--allow-media <ORIGIN>` names its origin, such as `https://meet.example.com`; repeat it for more origins.
A listed origin gets access without a prompt, and `--allow-media '*'` grants every website.
RDPEAI opens an AUDIO_INPUT channel while CEF requests microphone capture, feeds client audio to CEF, and closes the channel when capture stops.
The CEF microphone queue is reset on RDP disconnect so buffered audio cannot carry into a later connection.
RDPECAM enumerates the client's cameras and forwards a compatible color stream to CEF, closing the device channel when capture stops or setup fails.
The camera bridge supports H.264 (decoded to packed I420 via OpenH264; see `THIRD_PARTY_NOTICES`), MJPEG, YUY2, NV12, and I420.
Raw camera frames default to limited-range Rec.709, so cameras using other color spaces can show shifted colors.
If dynamic-channel creation or camera setup fails, capture may remain unavailable until capture restarts or the client reconnects.
A declined AUDIO_INPUT open is not retried until capture restarts or the client reconnects.
Pass `--allow-location <ORIGIN>` to redirect client geographic coordinates over `Microsoft::Windows::RDS::Location` (`MS-RDPEL`) into CEF's DevTools geolocation emulation and let that origin read them; repeat it for more origins, or pass `'*'` for every website.
Tabs always start with an empty geolocation override (`POSITION_UNAVAILABLE`) and clear client coordinates on channel close or disconnect, keeping host location services unreachable.
Web Authentication ceremonies go to the client over `WebAuthN_Channel` (`MS-RDPEWA`) unless `--webauthn=false` turns them off.
On connect, the bridge queries client platform-authenticator availability (`IUVPAA`), forwards registration, assertion, and cancellation with `clientDataJSON` and ceremony options, and clears availability and pending requests on disconnect.
With `--webauthn=false`, or when the client does not expose `WebAuthN_Channel`, Web Authentication requests fail closed without reaching host authenticators.
Passkey autofill (`mediation: "conditional"`) lists the client's passkeys for the site with `GET_CREDENTIALS` and offers them in the bottom bar; picking one sends the sign-in to the client for that passkey.
Clients before Windows 11 24H2 cannot list passkeys, so nothing is offered and the page's request keeps waiting, and conditional create (passkey upgrade) always fails, as the client cannot create a passkey without prompting.
Autofill needs a CEF runtime with the autofill C API; older runtimes report it unavailable.
A macOS ARM64 loopback test verified `MS-RDPEGFX` desktop streaming, synthetic client audio, `RDPSND` playback, camera frames (including H.264), `RDPEI` touch and pen input, `MS-RDPEL` geolocation, timezone emulation, pointer cursors, and WebAuthn ceremonies over RDP; the media suites check the same on Windows x64 and Linux x64 with a synthetic client, and physical devices remain unverified.
Desktop capture is always denied, so pages cannot capture the host display.

For tests, build with `--features device-simulator` and pass `--simulate-devices`.
The simulator streams a green camera image and a 440 Hz tone and answers WebAuthn with a test CTAP2 authenticator.
Its credentials are not secure; never enable it in a deployment.

## Redirected downloads

The server saves downloads unless `--downloads=false` turns them off; start the agent daemon with `--rdpdr-download-dir /absolute/download/folder`.
For a visible client, `ironrdp-viewer --rpc --rdpdr-download-dir /absolute/download/folder` uses the same restricted device.
On Windows, use an absolute drive-letter path without reparse points, not a UNC or verbatim path.
The folder must already exist, and untrusted local processes must not be able to modify the folder or hard-link its files.
It is announced as the download-only RDPDR filesystem device `DL`; the browser server never receives its physical path.
Existing files cannot be read, listed, changed, or overwritten through this device.
Native file dialogs and native print dialogs remain disabled; page file choosers and save choosers use the client's other drives (see [Uploads from client drives](#uploads-from-client-drives) and [Saving on client drives](#saving-on-client-drives)).
Pressing Ctrl/Cmd+P without a client printer renders the active tab to PDF inside the private staging directory and delivers `<title>.pdf` through the same bounded `DL` sink; with one, **Save as PDF** next to the printers does the same (see [Printing on client printers](#printing-on-client-printers)).
On Windows, connections exposing this device reject other device redirection; ordinary drive redirection is not an equivalent restricted sink.

Downloads are saved automatically, with collision-safe filenames.
CEF first writes into the private browser profile; a background thread then streams bounded RDPDR writes into a new temporary client file.
Flush, atomic non-replacing rename, and successful close are required before the Rust status bar reports completion.
If the rename acknowledgment is lost, or the following close fails or is unacknowledged, the client file may already exist even though delivery reports failure.
The status bar separates browser and client byte counts and provides **Cancel all** without covering browser content.
Closing a tab navigates its page to `about:blank` while its active downloads continue; **Cancel all** still cancels them.
The browser accepts a before-unload prompt for the closed tab, but a hung renderer can delay page termination.
Tab closure is not a security boundary and does not guarantee immediate network shutdown or stop service workers.
A concurrent download failure remains visible while other transfers finish.
Completed client files survive disconnect and browser shutdown; normal cancellation and teardown attempt to remove unpublished client and staging files.
Cleanup failures are logged and can leave incomplete files; cleanup is not crash recovery.

Defaults are 1 GiB per file, 4 GiB per browser run, and two concurrent downloads.
Configure them with `--download-max-file-bytes`, `--download-max-session-bytes`, and `--download-max-concurrent`.
File limits must be 1 byte through 1 GiB, concurrency must be one or two, and the session limit must be at least the file limit.
Failed and cancelled downloads consume the bytes already observed; reconnecting does not reset that browser run's budget.
CEF callbacks can overshoot a limit before cancellation, so these checks prevent publication of oversized files but are not a hard staging-disk quota.

Missing `DL` devices and rejected transfers produce explicit errors rather than falling back to the host Downloads folder.
Delivery failures fence the RDP connection.
Disconnecting with an unacknowledged filesystem request stops the browser server, preventing a queued request from reaching another connection; restart it afterward.
Removing the download device disconnects the session.
RDPDR reinitialization cancels downloads from the previous device epoch; an unacknowledged request also stops the server.
Idle reconnects, completed downloads, and disconnects during browser-side downloading do not require that fallback.
The browser server rejects inbound RDPDR messages larger than 1 MiB before reassembly, including when downloads are disabled.
Use the [native download policy][download-policy] for client-side limits and filesystem assumptions.

## Uploads from client drives

A page's file chooser (`<input type="file">`) opens a file panel at the bottom of the browser instead of a native dialog.
The panel lists the drives the client redirects, such as mstsc's **Local Resources** > **Drives** or the agent's `--rdpdr-drive NAME=VOLUME_ROOT` on Windows, and browses their folders; it never shows the host's files.
Picking files and choosing **Upload** (or Enter) copies them over RDPDR into the private browser profile and gives the page those copies, under the client's file names.
The panel takes mouse clicks and the keys Up, Down, Page Up, Page Down, Home, End, Space (pick), Enter, Backspace (up a folder), and Escape (cancel).
Files that do not match the page's `accept` types show dimmed but can still be picked, as with a native chooser's "All files".
A folder chooser (`webkitdirectory`, or `showDirectoryPicker()`) asks for a folder instead: **Upload folder** copies the folder shown, with every folder in it, and gives the page the copy under the client's folder name.
A folder upload counts every file it holds against the limits below, and takes at most 1,000 folders nested at most 32 deep.

Uploads only open client files and folders to read them; only saves (see [Saving on client drives](#saving-on-client-drives)) create or write client files, and nothing renames or deletes them.
Hidden and system entries are not listed or uploaded, and a folder lists at most 2,000 entries.
Copies are deleted when the client disconnects, so a page that keeps a picked file past a reconnect can no longer read it.
Defaults are 1 GiB per file, 4 GiB per connection, and 100 files per upload.
Configure them with `--upload-max-file-bytes`, `--upload-max-session-bytes`, and `--upload-max-files`; `--uploads=false` refuses every chooser.
The download drive `DL` is never offered for uploads.
Redirecting a drive lets the server read all of it; the browser only reads what the panel lists and the files picked in it, and pages see only the files picked.
On Windows, the agent refuses other drives on a connection that exposes `DL`, so it offers either downloads or uploads; mstsc offers drives but not `DL`.

## Saving on client drives

A page's save chooser (`showSaveFilePicker()`) opens the file panel in its save mode, with a file name box that starts with the page's suggested name.
Browsing to a folder of a client drive and choosing **Save** (or Enter) writes the file there over RDPDR; a file of that name is only replaced once the panel has said it exists and **Save** is chosen again.
The page writes into a copy in the private browser profile, and each version is written to the client once it has stopped changing for half a second, so a page that keeps its file handle and writes again updates the client's file.
The bottom bar shows each write's progress and what it came to.
File names cannot hold `\ / : * ? " < > |`, end with a dot or a space, or take a name Windows keeps for devices.

When the client offers drives but no `DL` device, as mstsc does, downloads and **Save as PDF** use the same panel: the file is staged in the browser profile and written to the folder picked once both are ready.
The download limits above apply to those files, and `--downloads=false` refuses them and page save choosers alike.
Saves are written one after another, after any upload the panel is running; disconnecting drops the saves not yet written.

Page folder choosers and save choosers need a CEF runtime that carries cef-distro's embedder file chooser changes: Chromium otherwise confirms a folder upload, and refuses files staged in the browser profile, through tab dialogs a windowless browser never shows, so the page waits.

## Printing on client printers

The server advertises printer redirection (`MS-RDPEPC`), so clients announce their printers, such as mstsc's **Local Resources** > **Printers**.
Pressing Ctrl/Cmd+P then offers the client's printers in the bottom bar, its default printer first, with **Save as PDF** while downloads are on; the bar shows at most three printers.
Picking a printer renders the page to PDF in the private browser profile, rasterizes each page at 300 pixels per inch, and sends the pages as an XPS document over RDPDR to the client's print queue, which prints it with the printer's own driver and defaults.
The bottom bar shows the job's progress and what it came to; the PDF is deleted once the job is built.

Only printers announced as taking XPS, as mstsc's Easy Print printers are, are offered; the server refuses other printers, such as FreeRDP's, whose drivers expect their own printer language.
Pages print in the size the page's CSS `@page` rule sets, else US Letter; the client's paper and orientation settings do not change the layout.
Text and vector graphics print as images, so they print at 300 pixels per inch rather than at the printer's resolution, and very large pages print at less.
Jobs go to the client one after another, each in 64 KiB writes, and each request waits as long as the client takes to answer it.
A printer that saves to a file, such as Microsoft Print to PDF, asks for the file name on the client once the job starts, and later jobs wait until it is answered; a client that never answers holds them until it disconnects.
Scripted printing (`window.print()`) stays disabled; `--printers=false` refuses printers, and Ctrl/Cmd+P then saves a PDF.

## End-to-end test

```sh
python3 browser/server/testing/e2e.py \
  --server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --agent target/debug/ironrdp-agent
```

The runner starts a private loopback HTTP fixture, server, and agent daemon.
It first checks that the server refuses a wrong password and a client without NLA, then logs on with the run's `server.password`.
It drives the browser exclusively through RDP mouse, scancode, and Unicode input.
Decoded agent screenshots check page colors, clicks, physical key identity and case, exact Unicode text and Backspace, and browser focus after leaving address editing.
They also check cookies, local storage, IndexedDB write/reopen/read, select-popup composition and dismissal, scrolling, address navigation, history, reload, keyboard/mouse tabs, resizing, and reconnect.
The runner checks repeated text entry, but the agent inserts a release between repeated presses and cannot verify DOM key-repeat flags.
A second server run checks that prior cookies and local storage are absent.
The runner also checks server exit status and profile removal.
On Linux or Windows, substitute the packaged executable and native agent paths.
Windows uses a unique named pipe and sends Ctrl-Break to a new console process group; Unix uses a private socket and SIGINT.
Screenshot color comparisons allow eight levels per RGB channel because the negotiated EGFX AVC420 (H.264) and RemoteFX codecs are lossy; geometry and distinct fixture states are still checked.

Run the private clipboard test against the custom macOS bundle and verify that stock CEF fails closed:

```sh
python3 browser/server/testing/clipboard.py \
  --server-bin browser/server/artifacts/clipboard-bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --stock-server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --agent target/debug/ironrdp-agent
```

The runner checks text, HTML, and PNG in both directions, unchanged host pasteboard state, and profile cleanup.
It also reconnects with clipboard redirection disabled and verifies that the prior connection's private clipboard data is unavailable.

Check remote devices with a simulator bundle built against the patched CEF:

```sh
cargo run --locked --manifest-path browser/server/Cargo.toml \
  --features bundle,device-simulator --bin package-cef -- artifacts/devices-bundle
python3 browser/server/testing/devices.py \
  --server-bin browser/server/artifacts/devices-bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --agent target/debug/ironrdp-agent
```

The runner checks simulated WebAuthn registration, camera pixels, microphone level, desktop-capture denial, and clean shutdown.
It also checks that microphone permission is denied by default and to an origin missing from `--allow-media`, and granted to a listed one.
To run only those checks, use a patched CEF bundle built without `device-simulator`:

```sh
python3 browser/server/testing/devices.py \
  --server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --agent target/debug/ironrdp-agent \
  --permission-only
```

The WebAuthn check serves the fixture from `localhost` because WebAuthn rejects IP-address origins.
Reports and logs are under `browser/server/artifacts/devices-e2e/run-*/`.

Test media over RDP with a patched bundle built without `device-simulator`:

```sh
cargo build --locked --manifest-path browser/server/Cargo.toml --features media-fixture --bin rdp-media-fixture
python3 browser/server/testing/rdp_media.py \
  --server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --client-bin browser/server/target/debug/rdp-media-fixture --restart
python3 browser/server/testing/rdp_media.py \
  --server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --client-bin browser/server/target/debug/rdp-media-fixture --without-devices
```

The client negotiates `MS-RDPEGFX` `AVC420`, sends a synthetic camera frame, microphone tone, `MS-RDPEL` location fix, mouse hover, and `RDPEI` touch and pen contacts, verifies `RDPSND` playback and pointer bitmaps, and answers `RDPEWA` WebAuthn ceremonies without accessing host devices, location services, or clipboards.
The first run stops and restarts both capture channels on the same connection and verifies WebAuthn registration, assertion, and cancellation.
Use `--camera-format h264`, `--camera-format nv12`, `--camera-format yuy2`, or `--camera-format mjpeg` to test those formats instead of I420.
Use `--reconnect` instead of `--restart` to reconnect while capture remains active and check the new client's media.
Use `--hotplug` instead of `--restart` to remove and re-advertise a camera while capture remains active and check the replacement's frames.
The `--reconnect` and `--hotplug` checks require I420.
The second run checks for silence, missing camera frames, and WebAuthn rejection when the client redirects no devices.
The runner pins the server certificate and records results under `browser/server/artifacts/rdp-media-e2e/run-*/`.
It does not check physical-device interoperability.

Evidence is written under `browser/server/artifacts/e2e/run-*/`: `report.json`, screenshots, agent command/output logs, and per-server logs and certificates.
On Unix, CEF logs are copied out of the profile on orderly shutdown; on Windows, CEF writes directly to `cef.log` in the artifact directory.
Logs and profiles may contain visited URLs or site data; treat artifacts accordingly.
The runner uses a short, private `.cef-*` IPC directory to stay below macOS Unix-socket path limits and removes it afterward.

Run rendering and redirected-download acceptance together:

```sh
python3 browser/server/testing/downloads.py \
  --server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --agent target/debug/ironrdp-agent
```

This runner selects its own private client directory and enables downloads with small test limits.
It retains the rendering checks and compares client bytes and SHA-256 hashes against independent loopback HTTP payloads.
Coverage includes binary, empty, Unicode, duplicate, redirected, unknown-length, multi-chunk, and Ctrl/Cmd+P PDF downloads; concurrent transfers; exact file/session limits; interrupted responses; a file chooser that offers no drive; cancellation; missing or rejected devices; refused client writes; closing a download's tab and unloading its page; disconnects during browser downloads and RDPDR writes; and SIGINT during a browser download.
It checks terminal RDPDR acknowledgments, temporary-file cleanup, profile removal, persistence of completed files, and a fresh connection after interruption.
The Windows write-denial case temporarily changes the test directory's ACL and restores it afterward.
Status-bar-visible checks cover new tabs, desktop resizing, popup composition, and the browser's bottom-most controls.
The browser server's handling of refused rename or close responses and acknowledgement timeouts is checked with a controlled RDPDR adapter, not a real agent.
Reports, screenshots, command logs, and per-server logs are under `browser/server/artifacts/download-e2e/run-*/`.
Use `--skip-baseline` only when rerunning the download cases independently.

To verify a download through the visible RPC viewer, build `ironrdp-viewer` and run:

```sh
python3 browser/server/testing/viewer_download.py \
  --server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --agent target/debug/ironrdp-agent \
  --viewer target/debug/ironrdp-viewer
```

The viewer test also checks a pre-connection resize, resize after reconnecting, and a client-initiated disconnect.
It has passed on macOS and Windows ARM64.

Check uploads from a folder the agent redirects as a drive (Windows only):

```sh
python3 browser/server/testing/uploads.py \
  --server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --agent target/debug/ironrdp-agent
```

The page opens its file chooser, the runner browses the drive in the file panel and picks two files, one larger than an RDPDR read, and the page reports their names, sizes, and SHA-256 hashes.
It also checks cancelling, and that the staged copies are deleted when the client disconnects.
The agent redirects whole volumes only, and its drive backend follows no reparse point, so a `subst` letter cannot stand in: the runner redirects the volume holding its artifacts and walks the panel down to its folder with the keyboard.

Check the client download boundary through real RDPDR requests from a separate test server:

```sh
cargo build --locked --manifest-path browser/server/Cargo.toml --features runtime --bin rdpdr-policy-fixture
python3 browser/server/testing/rdpdr_policy.py \
  --server-bin browser/server/target/debug/rdpdr-policy-fixture \
  --agent target/debug/ironrdp-agent
```

The fixture attempts reads, listing, device controls, mutation of existing files, traversal, links, replacement, unowned handles, and post-publication writes and deletion.
It verifies the protocol replies, including the exclusive-create information field, and the client files left behind.
It also replaces the selected directory path after daemon startup and verifies that writes remain in the pinned directory.
Reports and logs are under `browser/server/artifacts/rdpdr-policy-e2e/run-*/`.

Run repeated single-interrupt shutdowns with `--phase startup`, `immediate`, or `ready`:

```sh
python3 browser/server/testing/shutdown.py \
  --server-bin browser/server/artifacts/bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server \
  --phase ready --iterations 100
```

Each iteration checks the exit status, profile removal, and shutdown of CEF helpers using that profile.
The `ready` phase waits for a helper before signaling the server.
Reports and logs are under `browser/server/artifacts/shutdown-stress/run-*/`.
On macOS or Linux, replace `--iterations 100` with `--iterations 1 --fail-log-copy` to check profile retention when the CEF log cannot be copied.
The probe saves the retained log and removes its test profile after the helpers stop.
On Windows, use the packaged executable and add `--hold-profile-lock` in the `ready` phase to check retrying a temporary sharing violation.

The pure shell/framebuffer tests do not require a native CEF build:

```sh
cargo test --locked --manifest-path browser/server/Cargo.toml
```

Check native targets with Clippy after building the bundle:

```sh
cargo clippy --locked --manifest-path browser/server/Cargo.toml \
  --features bundle --all-targets -- -D warnings
```

## Boundaries and limitations

CEF initialization, message pumping, callbacks, and browser commands stay on the main/UI thread.
Borrowed paint buffers are copied before callbacks return.
Complete per-tab surfaces are composed with clipped popup surfaces and the in-memory chrome; the RDP thread receives only the latest complete desktop frame.
Frames are rate-limited to 30 Hz, dimensions and callback/input queues are bounded, and queue exhaustion during normal operation is fatal rather than silently dropping key or button transitions.
When `MS-RDPEGFX` is negotiated without `AVC420`, unchanged pixels outside the changed bounding rectangle are omitted; baseline `MS-RDPBCGR` fallback sends full frames rather than tracking CEF damage rectangles.

The helper initializes CEF's macOS sandbox, and the server does not disable browser web security, website certificate validation, or renderer sandboxing.
In a Linux ARM64 VM, compositor-bearing CEF children ran unprivileged with seccomp and separate user and PID namespaces.
In a Windows 11 ARM64 VM, observed renderers had untrusted-integrity tokens and belonged to a job, but were not AppContainers.
These observations do not enumerate every child or prove container isolation.
GPU rendering, remote debugging, native context menus, and external-protocol launches are disabled.
Downloads require the dedicated client device, and `--downloads=false` turns them off.
CEF's process-private clipboard is always active; `--clipboard=false` turns off CLIPRDR redirection.
Browser audio output never plays on the host; active-tab PCM streams over `RDPSND` unless `--audio=false`, and microphone input can arrive through `RDPEAI`.
This isolates page clipboard operations from the host pasteboard but does not virtualize the host filesystem, network, keychain, or permission prompts.
Page file, folder and save choosers never open a host file picker; they browse the client's redirected drives, and `--uploads=false` refuses them.
Printing never reaches a host printer; pages print on the client's redirected printers, and `--printers=false` refuses them.
On macOS, Chromium can read a [host Chrome brand][chromium-brand] and send an [RLZ request][chromium-rlz] that may include a machine identifier.
Only HTTP, HTTPS, and `about:blank` navigations are supported; allowed new-window requests become tabs.
Media and WebAuthn permissions are decided without prompts; other permission prompts and arbitrary websites are not covered by the fixture.

The `UNTESTED:` property at the resize bridge is CEF's UI-thread paint ordering across rapid size changes.
Queued paints carry Rust generations and wrong-size frames are rejected, but CEF does not provide a native resize token for a late paint after dimensions cycle back.
Recheck that ordering when changing the CEF version or message pump.

A fresh profile and Chromium's renderer sandbox do not replace container hardening, network policy, tenant isolation, resource enforcement, authorization, or secure teardown for a deployed RBI service.

[download-policy]: ../../crates/ironrdp-rdpdr-native/README.md
[chromium-brand]: https://github.com/chromium/chromium/blob/8954d18543712dc11b97c3aca0a6e714aa2d7dcd/chrome/browser/google/google_brand_mac.mm
[chromium-rlz]: https://github.com/chromium/chromium/blob/8954d18543712dc11b97c3aca0a6e714aa2d7dcd/rlz/lib/financial_ping.cc
[vc-redist]: https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist
