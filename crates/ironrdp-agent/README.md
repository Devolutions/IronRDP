# IronRDP Agent

A CLI-driven RDP client designed for programmatic (e.g. LLM) consumption.

The `ironrdp-agent` binary is the CLI for the persistent daemon support:

- **Daemon** (`ironrdp-agent daemon start`): a long-lived background process implemented by [`ironrdp-daemon`] that owns the [`ironrdp-client`] engine and one RDP session.
  It stays alive across CLI invocations and serves requests over a local IPC transport (a Unix domain socket on Unix, a named pipe on Windows).
- **Gateway forward** (`ironrdp-agent gw-forward`): a foreground listener that relays TCP through
  an RD Gateway without an RDP session or the daemon.
  `--socks5` serves SOCKS5 CONNECT (no auth); `--target HOST:PORT` is an SSH `-L`-style fixed forward.
  Credentials come from `--username`/`--password` or `RDG_USERNAME`/`RDG_PASSWORD`, falling back to
  `RDP_USERNAME`/`RDP_PASSWORD`.
  `--no-channel-binding` is for a gateway behind a proxy that terminates TLS with its own certificate.
  The listener defaults to `127.0.0.1`; do not expose unauthenticated SOCKS5 to untrusted networks.
- **CLI** (`ironrdp-agent <op> …`): a short-lived invocation that opens the IPC endpoint, sends one request, prints the response, and exits.

Run `ironrdp-agent --help-agent` for a structured, machine-readable description of every operation.

For automation, always use `connect --no-prompt`, including in SSH, tmux, or other terminal-backed environments.
It returns after the daemon accepts the request; poll `status` for the connection outcome.

## Daemon lifecycle

`connect` starts the default per-user daemon automatically if it is not running.
The daemon remains running after `disconnect` or after you close the terminal; stop it explicitly when finished:

```powershell
ironrdp-agent connect --server rdp.example.test
ironrdp-agent daemon status
ironrdp-agent daemon stop
```

To list and disconnect the RDP session without stopping the daemon:

```powershell
ironrdp-agent session list
ironrdp-agent session disconnect
```

Each daemon owns at most one session.
Optionally pass `--server rdp.example.test` to verify the active destination before disconnecting; it does not select a different daemon or session.
The existing `ironrdp-agent disconnect` command remains an alias.
Both disconnect commands wait for the session to end while leaving the daemon running.

To read what the server reported about the session:

```powershell
ironrdp-agent session info
ironrdp-agent session info --format json
```

It reports the remote session ID, whether the logon completed, the network characteristics the server measured, its monitor layout and the last logon error, warning or status.
A fact the server has not sent is left out, or `null` in JSON, and all of them are cleared when the server redirects the connection or a resize falls back to a new connection.
The logon reads as not completed until the server's logon notification arrives.
A logon that is still continuing, or that has failed, is reported as the logon error or status instead.
With one reply to print, `--format ndjson` prints the same single JSON line as `--format json`.

A disconnect leaves the user's session running on the host.
To end it, log the user off instead:

```powershell
ironrdp-agent session logoff
```

RDP has no message that asks the host to log the user off, so `session logoff` (alias `logoff`) asks Devolutions Agent (the NOW agent) running inside the remote session to sign out.
It fails without touching the session when the host does not run Devolutions Agent.
The command waits up to `--timeout-secs` (default 60) for the host to end the session.
It succeeds only when the host ends the session with a logoff reason; a session that ends for another reason is an error, because the user's session may still be running.
An application with unsaved work can hold the sign-out until someone answers it on the remote desktop.

Use `daemon start` to launch it without connecting, or `daemon start --foreground` to keep its logs in your terminal.
The old `daemon-start` command remains a foreground alias.
`daemon list` reports the default daemon if running; custom `--endpoint` values are not discoverable and can be queried with `daemon status --endpoint NAME`.
An already-running daemon retains its startup settings: stop it before changing `--overlay`, `--rdpdr-drive`, `--rdpdr-download-dir`, `--smartcard`, or `--skip-certificate-check`.
If another daemon wins a concurrent startup, this launch fails rather than adopting unverified settings; inspect `daemon status` before retrying.
Use `connect --no-auto-start` to require an existing daemon.
An explicit `--endpoint NAME` requires `connect --auto-start` to start its own daemon; `--backend active-x` never starts one.
Background daemon logs are written to `%LOCALAPPDATA%\ironrdp-agent\daemon.log` on Windows or `$XDG_STATE_HOME/ironrdp-agent/daemon.log` (default `~/.local/state`) on Unix.
The operational log is truncated as it reaches 2 MiB, including while the daemon is running.
Passwords supplied to `connect` travel through IPC rather than child process arguments; the background daemon does not inherit the standard RDP and RD Gateway password environment variables.

## Personal Microsoft accounts

To sign in to a Windows PC with a personal Microsoft account, pass `MicrosoftAccount` as the domain and the full email address as the username.
With `RDP_PASSWORD` set for the client process, run

```sh
ironrdp-agent connect --server pc.example.test --domain MicrosoftAccount --username person@example.com
```

Without an explicit domain, the client interprets the email address as a user principal name (UPN).
The prebuilt `ironrdp-agent-v0.1.0` binaries reject the example above with `invalid username` before Windows checks the password.
Use a build with `sspi` 0.22 or later, which [accepts `@` in down-level account names][sspi-microsoft-account].

[sspi-microsoft-account]: https://github.com/Devolutions/sspi-rs/pull/719

## Experimental Remote Credential Guard

Build with `--features remote-guard`.
Set `RDP_USERNAME` and `RDP_PASSWORD` in the calling process, then use a dedicated daemon endpoint:

```powershell
$endpoint = '\\.\pipe\ironrdp-agent-rcg-test'
ironrdp-agent --endpoint $endpoint connect --auto-start --no-prompt --server rdp.example.test --remote-guard
ironrdp-agent --endpoint $endpoint status
ironrdp-agent --endpoint $endpoint daemon stop
```

`--remote-guard` requires Kerberos for the initial logon, retains the authenticated context for MS-RDPEAR, and never falls back to password delegation or initial NTLM authentication.
The value mirrors CredSSP package selection: `negotiate` (the default) redirects both Kerberos and outbound NTLMv2 and the remote side picks per connection, while `kerberos` and `ntlm` restrict redirection to one package.
The equivalent property is `ironrdp_remote_guard:i:0|1|2|3` or `ironrdp_remote_guard:s:disabled|negotiate|ntlm|kerberos`.
Named flags override file and `--prop` values, but the daemon overlay still wins.
An unsupported build or invalid policy fails explicitly.

RCG requires strict TLS validation, a Kerberos-capable account, and a reachable KDC discovered through DNS or configured through `kdcproxyurl`/`kdcproxyname`.
DNS discovery requires a DNS account realm, not a NetBIOS domain; use a UPN or an unqualified username with `--domain AD.EXAMPLE.TEST`.
To retain a SAM/NetBIOS identity, supply the KDC explicitly, for example `--prop kdcproxyurl:s:tcp://dc.ad.example.test:88`.
It does not support named-pipe RDP, RDCleanPath, VMConnect, or automatic reconnection.
Do not use `--skip-certificate-check`; pin a verified certificate if its issuer is not trusted.
Initial RCG logon and fresh-logon NTLMv2 redirection have been verified under strict TLS; outbound Kerberos service-ticket redirection remains unverified against a live target.
See the [connector limitations][rcg-build].

[rcg-build]: ../ironrdp-connector/README.md#experimental-remote-credential-guard

## ActiveX backend

On Windows, an ActiveX host can expose its session through the same local RPC protocol. Start the
host with `IRONRDP_ACTIVEX_RPC=1`, then use `--backend active-x` for agent operations. The agent
uses the per-user `ironrdp-activex` endpoint by default and never attempts to start an ActiveX host.
Use `--endpoint` when the host selected `IRONRDP_ACTIVEX_RPC_ENDPOINT`.
The RAIL audit commands, `wait-frame` and terminal `attach` require the daemon backend.

`connect` accepts `RDP_HOSTNAME`, `RDP_USERNAME`, and `RDP_PASSWORD` as defaults for its named
connection flags. Explicit flags override those process-local values. The native MSTSC bridge uses
these only when it is explicitly enabled; `RDP_AUTOLOGON` is active only when its value is exactly
`1`, and requires nonempty username and password values.

## Download directory

Start the daemon with `ironrdp-agent daemon start --rdpdr-download-dir /absolute/download/folder` to expose one existing directory as the download-only RDPDR device `DL`.
On Windows, supply an absolute drive-letter path without reparse points; UNC and verbatim paths are not supported.
Use a dedicated directory and files that untrusted local processes cannot modify or hard-link.
The option does not expose existing files for reading or modification.
The daemon pins the directory at startup, even if its path is later replaced.
The server must support exclusive flat-file creation, writes, flush, non-replacing rename, and close.
Rename commits a completed download; close or disconnect attempts to remove unpublished files, while completed downloads remain.
Cleanup failures are logged and retried before a new file, channel reset, or reconnect; those operations fail until cleanup succeeds.
Process termination can leave incomplete files.
Writes are limited to 1 MiB per request and files to 1 GiB.
This option neither mounts a remote drive nor enables browser uploads.
On Windows, it cannot be combined at startup with unrestricted drive or smartcard redirection.
Connections using it also reject other drive, smartcard, printer, or port redirection.

## Windows filesystem redirection

On Windows, start the daemon with one or more `--rdpdr-drive NAME=VOLUME_ROOT` options to opt in to static filesystem redirection.
For example, `ironrdp-agent daemon start --rdpdr-drive System=C:\ --rdpdr-drive Data=D:\` exposes two local volumes to every session created by that daemon.
Each root must be a unique existing local volume root in the exact `C:\` form, and each protocol-visible name must be unique case-insensitively and contain at most seven ASCII letters, numbers, spaces, underscores, hyphens, periods, or a trailing colon.
The configured drives are fixed for the daemon lifetime; hot-plug and rescan are not supported.

## Windows smartcard redirection

On Windows, enable WinSCard smartcard redirection with `daemon start --smartcard`, overlay/connect property `ironrdp_smartcard:i:1`, or a sandbox config with `SmartCardRedirection` enabled.
Smartcard can be enabled without redirected drives (smartcard-only RDPDR).
Connect-time `ironrdp_smartcard:i:0` disables it for that session even when the daemon was started with `--smartcard`.

## TLS certificate validation

The daemon performs strict certificate and hostname validation by default.
For an explicitly authorized test endpoint, start the daemon with `daemon start --skip-certificate-check`.
This startup-only flag accepts any certificate and server name, so it is vulnerable to on-path attacks and is unavailable through `connect`.

To accept one server's certificate without disabling validation, pin its fingerprint in the known-certificates store.
In an interactive terminal, `connect` waits for the outcome and prompts like mstsc when the certificate cannot be verified:

```text
The identity of the remote computer cannot be verified.
  endpoint: it-help-rdm:3389
  problem:  ...
  SHA-256:  <sha256>
Connect anyway? [y]es once, [a]lways trust this certificate, [N]o:
```

`y` accepts it for this connection only, and `a` also saves it to the store.
Pass `--no-prompt` to keep the non-blocking behavior; `connect` never prompts when stdin or stderr is not a terminal.
Otherwise, when strict validation fails, `status` reports the certificate's SHA-256 fingerprint and the command to trust it:

```text
ironrdp-agent cert trust it-help-rdm:3389 <sha256>
```

Verify the fingerprint out of band before trusting it.
A pinned certificate is accepted only for that `host:port`, even if it is expired or issued for another name.
If the server presents a different certificate, validation fails again.
The daemon reads the store on each `connect`, so no restart is needed.
Use `cert list` and `cert remove <ENDPOINT>` to review and revoke entries.
The store is `%APPDATA%\ironrdp-agent\known_certificates` on Windows and `~/.config/ironrdp-agent/known_certificates` elsewhere; `IRONRDP_AGENT_KNOWN_CERTIFICATES` overrides it.
Trust and removal operations lock the store through a retained companion `.lock` file and replace it atomically, preserving concurrent edits.

## Headless RemoteApp validation

The daemon-backend `rail` commands expose client-validated RAIL handshake, launch, and window-order evidence without rendering a RemoteApp UI or accepting raw protocol PDUs.
Connect in RemoteApp mode with `remoteapplicationmode:i:1` and a canonical `remoteapplicationprogram:s:<program>` property.
The client queues that program as the initial RAIL Execute request after the server handshake and keeps Client Info Alternate Shell and Working Directory empty.
An `alternate shell` value is only used as a compatibility fallback when `remoteapplicationprogram` is absent.
`connect` starts the daemon automatically when needed.
The target must publish and allow the requested RemoteApp.

```powershell
ironrdp-agent connect --no-prompt --server rdp.example.test --prop remoteapplicationmode:i:1 --prop remoteapplicationprogram:s:notepad.exe
ironrdp-agent rail status
ironrdp-agent rail --format ndjson events
ironrdp-agent rail execute notepad.exe --arguments C:\Temp\audit.txt
```

`rail events` retains 256 observations per connection generation.
Sequences remain monotonic across resize reconnects even though each new generation starts with fresh history.
When a caller resumes too far behind, the returned stream contains a `gap` event reporting the last sequence number no longer retained.
Set `N` to the latest sequence observed; `rail wait --after-sequence N --timeout-ms 30000` returns retained later observations immediately or waits up to 30 seconds without polling.
If an accepted local launch fails before it is sent, the event stream reports `execute_failed` with a stable reason and no working-directory or argument data.
Use `rail --format json` for one deterministic document or `rail --format ndjson` for one event per line.
The agent advertises no local RAIL shell-integration flags because it does not implement move/size, taskbar, cloak, z-order, or display-power behavior.
Closing the last application window does not automatically disconnect this headless client; use `disconnect` explicitly.

## Bounded Unicode input

`type-unicode --text TEXT` sends at most 96 Unicode characters in ordered FastPath input events.
The daemon reserves all queue slots before changing keyboard state, so queue backpressure sends none of a rejected request.
The ActiveX backend explicitly rejects this bulk input operation.

## Waiting for a frame

`status` reports the number of the most recent frame as `frame: N`, counted from 1 within the session.
`wait-frame --after-frame N` returns once a frame with a greater number arrives, without polling, and prints the same report as `status`:

```powershell
ironrdp-agent status                                          # frame: 12
ironrdp-agent mouse-button --button left --pressed true
ironrdp-agent wait-frame --after-frame 12 --timeout-ms 5000   # frame: 13
```

Read the number before the action whose result you are waiting for.
A frame the action produces can arrive before the next command runs, and it still satisfies the wait because its number is greater.
Each report carries the new number for the next wait, and `--after-frame 0` waits for the first frame of a session.
The command fails when the session ends or the timeout elapses first, so success always means a newer frame arrived.
The ActiveX backend reports no frame number and rejects `wait-frame`.

## Waiting for the session to end

A supervisor that expects its RDP client to run as long as the session, as WSLg's WSLGd does, launches `connect --wait`.
It returns only when the session ends, with success for a graceful end and an error when it fails.
When the daemon already has an active session to the same server and port, `--wait` waits on that session instead of refusing the request, so restarting the command does not drop the session.
A request that names no server, or a VMConnect request, never matches an active session.
`--wait` follows the session it started or found: if that session ends and another one takes its place before the next status check, `--wait` fails instead of reporting the other session.

## Terminal screenshots

`screenshot --terminal` renders the current frame inline instead of writing a PNG file:

```powershell
ironrdp-agent screenshot --terminal
ironrdp-agent screenshot --terminal --protocol sixel --columns 120
```

The protocol is detected from the environment: Kitty graphics for Kitty and Ghostty, iTerm2 inline images for iTerm2, WezTerm, and VS Code, and Sixel for Windows Terminal, foot, and mlterm.
Use `--protocol sixel|kitty|iterm2` when detection fails or picks the wrong one.
The image spans the terminal width unless `--columns` sets a smaller width.
Sixel output uses a palette of up to 256 colors built from each frame, with dithering for gradients.

## Attaching to a session

`attach` shows the daemon's live session in the terminal and forwards your mouse and keyboard to it:

```powershell
ironrdp-agent attach
```

Attachment exits and restores the terminal when the session ends, including while the menu is open.
Resize reconnections keep the attachment open; ActiveX attachment is unsupported.

Click **[Menu]** in the footer for Fit, Auto-fit, Refresh, Detach, and Disconnect; click an option or press 1–5, and press Esc to return to the desktop.
The menu pauses the terminal image and keeps its keystrokes and mouse clicks local; the RDP session continues running.
Click **[Detach]** or press Ctrl+] to leave the terminal view without disconnecting the session.
Choose **5 Disconnect**, then confirm with `y` or click the confirmation row, to end the RDP session and leave `attach` while keeping the daemon running.
Press `n` or Esc at the confirmation to cancel.
Click **[Fit]** or press Ctrl+\ to resize the remote desktop to fill the terminal.
Auto-fit is on by default and resizes on attach and after terminal resizes; use `--no-fit` to disable it or toggle it in the menu.
Resizing uses the Display Control channel (RDP 8.1 dynamic resolution) and falls back to reconnecting when the server does not support it.
The frame refreshes every 250 ms (`--interval-ms`) and redraws only when it changes.
Clicks land on the centre of the terminal cell under the pointer, so precision is one cell.
Plain characters are typed as Unicode, so any keyboard layout works.
Shortcuts with Ctrl, Alt, or Win, and keys such as arrows or F1–F12, are sent as US-layout scancodes.
Each key press/release sequence is sent as one bounded IPC input transaction so a rejected request cannot leave a modifier pressed.
Pasted text is typed as Unicode.

Windows Terminal draws Sixel images on a 10×20-pixel cell grid, which `attach` assumes when the terminal does not report its cell size.
If clicks land in the wrong place in another terminal, pass its cell size, for example `--cell-size 9x18`.

## Hyper-V VMConnect

On Windows, the daemon can connect to a Hyper-V VM console through the host's VMConnect endpoint on port 2179.
Use `--vmconnect-current-user` for native SSPI authentication with the caller's Windows logon token.
The local host defaults to `localhost`, so this path needs neither `--server` nor a reusable password.

```powershell
ironrdp-agent connect --vmconnect <VM_ID> --vmconnect-basic --vmconnect-current-user
ironrdp-agent screenshot vm-console.png
```

List VM IDs with `Get-VM | Select-Object Name, Id`.
The basic console accepts Hyper-V's private frame-buffer DVC and copies the host-created shared-memory DIB into the daemon's retained frame.
Omit `--vmconnect-basic` for Enhanced Session mode.
Omit `--vmconnect-current-user` and supply host credentials when integrated authentication is not appropriate.

## Hyper-V sockets

On Windows, the daemon can connect over a Hyper-V socket to an RDP server listening on `AF_VSOCK` inside a local VM, such as the WSLg server in the WSL VM.
`--server` is the VM ID and `--hvsocket-service-id` the service inside it, as in `msrdc /v:{VMId} /hvsocketserviceid:{ServiceId}`.
The service ID of vsock port `N` is `N` as eight hex digits followed by `-FACB-11E6-BD58-64006A7986D3`.
The connection uses standard RDP security with no encryption (`PROTOCOL_RDP` / `ENCRYPTION_LEVEL_NONE`) and needs no username or password.

```powershell
$vmId = wsl.exe -e wslinfo --vm-id -n
ironrdp-agent connect --no-prompt --server $vmId --hvsocket-service-id 00000001-FACB-11E6-BD58-64006A7986D3
```

The same settings in a `.rdp` file are `hvsocketenabled:i:1`, `hvsocketserviceid:s:{ServiceId}`, and `full address:s:{VMId}`.

## Windows Sandbox

On Windows with the Windows Sandbox feature enabled, the agent can create and attach to a sandbox over the product's default **named-pipe** transport (`\\.\pipe\{VMId}`).
The connection uses standard RDP security with no encryption (`PROTOCOL_RDP` / `ENCRYPTION_LEVEL_NONE`).

```bat
:: create, inspect, and stop via WindowsSandboxServer gRPC
ironrdp-agent sandbox start
ironrdp-agent sandbox list
ironrdp-agent sandbox config <sandbox-id>

:: connect (starts the daemon if needed)
ironrdp-agent connect --sandbox-id <sandbox-id>
ironrdp-agent screenshot sandbox.png

:: shut down when finished
ironrdp-agent sandbox stop <sandbox-id>
```

The agent speaks `sandboxserver.SandboxCore` in-process over the per-user named pipe (`\\.\pipe\wsandbox\<md5(TokenUser)>-<md5(TokenOwner)>` on newer `MicrosoftWindows.WindowsSandbox` builds such as `0.8.114.0`, falling back to the legacy `\\.\pipe\wsandbox\<md5(TokenUser)>` layout) — no .NET helper is required.
WindowsSandboxServer must already be running; opening the Sandbox UI or invoking `wsb` starts it.
On retail builds that permit one active sandbox, stop that initial sandbox before using `sandbox start`; the agent reports server policy errors rather than bypassing them.
`sandbox start` accepts `--id <GUID>` and `--config <FILE>`, reads the same configuration XML accepted by `wsb start --config`, and prints the created sandbox Id.

Low-level escape hatch when you already have the pipe path and guest password:

```bat
ironrdp-agent connect --sandbox-pipe \\.\pipe\{VMId} -u WDAGUtilityAccount -p <password>
```

NamedPipe remains the default Windows Sandbox transport.
Use VMConnect for Hyper-V VMs rather than replacing the Sandbox recipe.

## WSLg shared memory

`--wslg-shared-memory-path WSL\{VMId}\wslg` names the object directory of WSLg's shared memory sections, as `msrdc /wslgsharedmemorypath:` does.
WSLg's compositor then draws each Linux window into a shared memory buffer, and the agent maps it and presents the window the way it presents an Enhanced RemoteApp window surface.
When the system distro mounts shared memory, the compositor waits for this channel before it shows any window, so a WSLg session needs the flag.

## Prebuilt binaries

Prebuilt, checksummed archives are attached to each GitHub Release under the `ironrdp-agent-v*`
tags. See the [Releases page](https://github.com/Devolutions/IronRDP/releases) for per-platform
download and verification instructions.

## Wire format

Messages are encoded with [`ironrdp-core`]'s `Encode`/`Decode` traits, length-delimited with a
little-endian `u32` byte-count prefix. There is no JSON anywhere. Both ends are the same binary at
the same version, so the format carries no version byte.

Connection configuration travels as a binary-encoded [`PropertySet`][`ironrdp-propertyset`] inside a
strictly-typed `Request::Connect`. Runtime operations (mouse, keyboard, status, logs, …) are
strictly-typed messages. `Request::Screenshot` returns the most recent frame as PNG bytes (with the
mouse cursor composited in — the agent enables software pointer rendering), which the CLI writes to
disk.

## Secrets

The daemon never exposes secrets to the IPC reader. `ConfigBuilder::build` strips every
`ironrdp_cfg::is_secret_key` property (`ClearTextPassword`, `GatewayPassword`, the RDCleanPath
token, …) before producing the `Config`, and the daemon seeds its live property bag from that
post-build configuration. Secrets therefore never reach the live bag, so property dumps, status,
and logs cannot leak them — no separate redaction pass is needed.

## Preloaded overlay

An operator can preconfigure any settings — credentials in particular — without handing them to the
IPC caller. Pass an overlay [`PropertySet`][`ironrdp-propertyset`] to `daemon start --overlay FILE`;
the daemon layers it on top of every `Request::Connect` before building the configuration (overlay
wins). When the overlay carries a secret (password/token), `Request::Status` reports
`credentials_loaded`, so a caller should check the status first to learn whether it still needs to
supply a password.

## Client add-ins

`--plugin NAME` loads a dynamic virtual channel plugin by the name mstsc uses for `/plugin:NAME`: the `Name` value of the `Software\Microsoft\Terminal Server Client\Default\OptionalAddIns\NAME` registry key, for the current user first and then for the machine.
WSL registers WSLg's start-menu plugin as `WSLDVC_PACKAGE`.

## Property overrides

`connect` and `daemon start` both accept repeatable `--prop KEY:TYPE:VALUE` flags using the same grammar as a `.rdp` file line (`TYPE` is `i` for integer or `s` for string).
For example, `--prop ironrdp_autologon:i:1 --prop username:s:admin` sets properties without dedicated flags.
Final precedence, low to high:

```
.rdp file → --prop overrides → named flags (--server/--username/…) → daemon's overlay
```

On `connect`, `--prop` overrides win over an optional `--rdp-file` but lose to named flags.
On `daemon start`, `--prop` overrides win over an optional `--overlay` file, and the resulting overlay wins over every `connect` request.

## Logging

Two logging concerns are kept separate:

- **Daemon logging** records IPC handling and lifecycle events through the global `tracing` subscriber.
  It defaults to `info`, can be tuned with `IRONRDP_LOG`, and writes to stderr in foreground mode or the per-user log file in background mode.
- **RDP session logging** is captured into a small, queryable in-memory ring buffer (read via
  `Request::QueryLogs`) instead of the terminal. It is installed as a thread-local subscriber for
  the session thread only (`tracing::dispatcher::with_default`), so it never becomes the global
  subscriber. It defaults to `debug`; a per-`Connect` `log_directive` (e.g. `ironrdp_connector=trace`)
  refines the filter to troubleshoot IronRDP itself.

## NOW remote execution

After an RDP session connects, the daemon injects a per-session `Devolutions::Now::Agent` DVC endpoint.
The endpoint is local to the daemon and is not shared between RDP sessions.
The daemon negotiates NOW in the background as soon as the remote host opens the channel, and again after each closure, because the host abandons a channel whose client stays silent.
It requests no heartbeat, because hosts that stay busy send none and `now-client` would close the healthy channel.
NOW protocol framing, capability gates, and command PDU handling are owned by the `now-client` dependency.
`ironrdp-daemon` owns the endpoint, the background negotiation, the reconnect boundary, and durable operation state.

Use the supported commands below after `connect`:

```shell
ironrdp-agent now capabilities
ironrdp-agent now run "notepad.exe"
ironrdp-agent now powershell "Get-Process"
ironrdp-agent now pwsh "Get-Date"
ironrdp-agent now exec process cmd.exe --parameters "/c echo hello"
ironrdp-agent now exec batch "echo hello"
```

`now run` is deliberately untracked and reports only local submission.
The Windows host opens its target as a file or URI without parsing command-line arguments; use `now exec process --parameters` for those.
Process, Batch, PowerShell, and pwsh commands are daemon-tracked unless `--detached` is supplied.
Tracked stdout and stderr chunks stream without line buffering; the CLI returns a terminal nonzero exit code directly for 1–255, or as 255 for wider values.
`now cancel`, `now stdin`, `now attach`, `now list`, and `now status` operate on daemon-owned operation IDs.
Initial stdin comes from `--stdin FILE` (or `-`) and must fit in one 16 MiB IPC message; live stdin is bounded to 1 MiB per request.
Use `--operation-id-file FILE` to persist an operation ID immediately after local submission for a later attach, cancellation, or stdin call.

When the host advertises Unicode-console support, `exec process` requests UTF-8 I/O: the host converts between UTF-8 and the process code page, so this is not a binary pipe.
Batch, PowerShell, and pwsh instead request a Unicode console with raw I/O.

PowerShell and pwsh use `-NoProfile` and `-NonInteractive` by default.
`--profile` and `--interactive` are explicit opt-outs.
The agent retains at most 8 MiB of output per operation, 32 terminal records, and 32 MiB across retained records.
`now attach --after-sequence N` replays bounded output then follows a running operation.
Live attachments are bounded and disconnect when they cannot keep up; attach again with the last sequence number to resume from retained output.
A session serves at most eight live attachments, counting the submitting command's own stream, and refuses another until one ends.
Use `now --format human|json|ndjson` for raw human streaming, a JSON result, or JSON event lines; JSON represents output bytes as arrays and is bounded to 8,192 events and 2 MiB of output.
Use NDJSON for unbounded streaming.

When no live NOW client exists, a request waits up to 30 seconds for a negotiated channel before the first successful connection, and up to 10 seconds afterwards.
The same bound covers a stalled handshake, which is reported as unavailable.
No Shell command, IPC request, capability, or execution mapping is exposed, even when a remote peer supports Shell.

## Localhost RDP workflow

The manual `.github/workflows/agentic-rdp.yml` workflow builds `ironrdp-agent`, enables localhost
RDP on a Windows runner, connects at the requested desktop size, drives the desktop through the
agent, and uploads logs and screenshots. Run the same scenario from an elevated Windows shell with:

```powershell
cargo build -p ironrdp-agent --release
.\testing\agentic-rdp\Invoke-AgenticRdpTest.ps1 -DesktopSize 1920x1080
```

The script temporarily changes local RDP settings and the current user's password. Use it only on a
disposable test machine.

## Live end-to-end test

The ignored live test uses `IRONRDP_AGENT_E2E_HOST`, `IRONRDP_AGENT_E2E_USERNAME`,
`IRONRDP_AGENT_E2E_PASSWORD`, and optional `IRONRDP_AGENT_E2E_DOMAIN`:

```powershell
$env:IRONRDP_AGENT_E2E = '1'
cargo test -p ironrdp-agent --test live_e2e -- --ignored
```

The RemoteApp variant uses `IRONRDP_AGENT_RAIL_E2E=1` plus the corresponding
`IRONRDP_AGENT_RAIL_E2E_HOST`, `IRONRDP_AGENT_RAIL_E2E_USERNAME`, `IRONRDP_AGENT_RAIL_E2E_PASSWORD`, and optional `IRONRDP_AGENT_RAIL_E2E_DOMAIN` variables.
It starts an isolated daemon with `--skip-certificate-check`, so run it only against an explicitly authorized test endpoint.

[`ironrdp-client`]: ../ironrdp-client
[`ironrdp-core`]: ../ironrdp-core
[`ironrdp-daemon`]: ../ironrdp-daemon
[`ironrdp-propertyset`]: ../ironrdp-propertyset
[`ironrdp-viewer`]: ../ironrdp-viewer
