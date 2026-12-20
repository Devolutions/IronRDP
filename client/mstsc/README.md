# IronRDP mstsc-style client

A Windows-only Remote Desktop client with a [Rustolonia] window around an in-process ActiveX control.
The control is either the `IronRDP.ActiveX` control linked into the executable or the one in Windows' own `mstscax.dll`.
The client drives either through the same `IMsRdpClient` automation interface that `mstsc.exe` uses.
It builds to one executable that needs no registration, installer or companion files.
Only the IronRDP control is inside it.
The Windows control is the `mstscax.dll` that ships with Windows, so the client depends on that file only when it is chosen.

## Build

Install Rust 1.94 or later, the MSVC build tools and Git, then run from this directory:

```powershell
.\build-static.ps1
```

The script downloads the static Rustolonia host that matches the version pinned in `crates/ironrdp-mstsc/Cargo.toml`, checks it against the checksums published with the release, and runs `cargo build --release --locked`.
It then fails unless the executable meets all of these conditions:

- It imports only Windows system libraries and no C runtime library.
- It delay-loads nothing.
- It embeds the common controls version 6 manifest.

The result is `target\release\ironrdp-mstsc.exe`.
The Rustolonia host, the IronRDP control, every native library they need and the C runtime are linked into it.
The Windows control is not: `mstscax.dll` stays a Windows-provided library that the client loads by name at run time.

The embedded control uses native Windows cursors rather than drawing pointers into desktop frames.
Windows controls cursor presentation; hardware-plane use is not guaranteed.
Legacy background-inverting pointer pixels remain limited by the [control's pointer decoder](../../crates/ironrdp-activex/README.md).

## Run

Copy `ironrdp-mstsc.exe` anywhere and start it.
The window opens as the connection dialog.
The **Computer** field starts focused; enter a computer and press **Enter** or select **Connect**.
Select **Show Options** for the **General**, **Display**, **Local Resources**, **Experience** and **Advanced** tabs.
Windows asks for the account and password in its own credential prompt.
The password is kept only in Windows Credential Manager, and only when you choose to save it.
The control validates the server certificate and shows its own warning for a certificate it cannot validate.

Settings are kept in `.rdp` files.
**Save As** and **Open** use any file, and **Save** rewrites the file last saved or opened, otherwise `Default.rdp`.
Keys the dialog does not edit survive a save.

The client keeps its own preferences in `%APPDATA%\IronRDP\mstsc\preferences.txt`: `ConfirmEnd`, `PinConnectionBar`, `ConnectionBarGeometry` and `Engine`.
The Windows control manages its native bar preferences in `HKCU\SOFTWARE\Microsoft\Terminal Server Client`; the IronRDP bar uses only the client's own preferences.

A session opens in full screen by default.
With the IronRDP control, rest the pointer anywhere in the top five pixels of the session monitor for a quarter second to reveal the client's connection bar.
It can pin itself, minimize, restore and close.
The bar follows the session window's monitor and display scale.
It is pinned by default; unpinned, it waits five seconds after its first appearance and three seconds after later activity.
Dragging, resizing, pointer presence, keyboard focus and modal dialogs keep it available.
It stays hidden while the client is minimized or another application is active.
Pin state, horizontal position and width are remembered between runs.

Drag the title to move it, either end to resize it, or downward to restore and drag the session window when Windows window arrangement is enabled.
The pin's tooltip names what a click will do.
High-contrast interaction inverts the system window/text colors, and Windows 10 adds a one-pixel border on the sides and bottom.
The bar disables its class shadow in high contrast and remote Windows sessions.

**Ctrl+Alt+Home** focuses the bar, **Tab** and **Shift+Tab** cycle its buttons, and **Escape** returns to the session without leaving full screen.
**Ctrl+Alt+Break** toggles full screen.
The bar-focus shortcut remains available with `/nobbar`, with only the window controls shown.
When the control reports network status, the quality button opens live connection information; unreported measurements remain unknown.
The Windows control draws its own bar, which the client's pin setting does not govern.

Closing the window or the IronRDP bar during a session asks for confirmation, then exits.
The Windows bar delegates closing to its control; when the control asks the host to confirm, the same dialog applies.
Cancelling keeps the session connected.
Tick **Don't ask me again** to stop the question, and delete the `ConfirmEnd` line from `preferences.txt` to restore it.

The window's system menu adds **Smart sizing**, **Full screen**, **About** and **Help**.
**F1** opens help, and **Ctrl+Tab** and **Ctrl+Shift+Tab** move between the dialog's tabs.

As in the Remote Desktop client (`msrdc.exe`), the client waits half a second after the window stops changing size before requesting the new remote resolution.
This covers dragging the border, maximizing, and entering or leaving full screen.
The client asks for at least 800 by 600 pixels, at the scale of the window's monitor, through `IMsRdpClient9::UpdateSessionDisplaySettings`.
Smart sizing is off unless the `.rdp` file sets `smart sizing:i:1`, and **Smart sizing** in the system menu changes it for the session and later connections.
While it is on, a window shows the whole remote desktop scaled without distortion, centred with bars at the sides or above and below; full screen and a session across several monitors fill the window instead.
Minimizing, restoring and an unchanged size ask for nothing, and a session across several monitors keeps its layout.
`dynamic resolution:i:0` in the `.rdp` file keeps the desktop at the size it connected with.
Graphics-pipeline sessions change size through a graphics reset without reconnecting.
Legacy graphics sessions use the Display Control deactivation/reactivation sequence on the same connection.
When Display Control is unavailable or the server does not answer, the IronRDP control reconnects at the new size.

The **More...**, **Settings...** and gateway dialogs edit a copy of the settings.
**OK** applies the copy, and **Cancel** or closing the dialog discards it.
An invalid gateway name keeps the gateway dialog open and focuses the name box.

Signing out or disconnecting from inside the remote session returns to the connection dialog without an error message.
A failed or unexpectedly dropped connection shows one message that names the cause, such as a refused connection, a timeout or a lost connection.
The message always ends with the numeric disconnect and extended reason codes, which are the only detail left when the control cannot describe the disconnect.

Both controls are activated through their class factories inside the process, so nothing is registered in COM.

## Remembered settings

The client remembers what stock `mstsc` remembers, in the same places, so both clients share them.
`...` below stands for `HKCU\Software\Microsoft\Terminal Server Client`.

| What | Where | Written |
| --- | --- | --- |
| Recent computers | `...\Default`, `MRU0` to `MRU9` | When the server accepts the sign-in: the address as typed goes first, an earlier spelling that differs only in case is dropped, and ten are kept. |
| Default settings | Hidden `Default.rdp` in Documents | When the client closes, unless the settings came from another file, and by **Save**. The dialog starts from it unless a file is given. |
| User name hint | `...\Servers\<computer>\UsernameHint` | Read when neither the dialog nor saved credentials name an account. The IronRDP control leaves it unchanged; the Windows control manages its own hint. |
| Saved credentials | Credential Manager, `TERMSRV/<computer>` | When the server accepts a sign-in for which **Allow me to save credentials** or the prompt's **Remember me** was checked. |
| Certificate exception | `...\Servers\<computer>\CertHash` | By the control when **Don't ask me again for connections to this computer** is ticked in its certificate warning. It covers only an untrusted issuer or a name mismatch for that exact certificate. |

`<computer>` is the address without its port.
With credentials saved for the computer in the **Computer** box, the dialog shows their account with **edit** and **delete** links, and connecting uses them without asking.
**Always ask for credentials**, saved as `prompt for credentials` in the `.rdp` file, and `/prompt` bring the prompt back.
Saved credentials that end a connection after the computer was reached, but before the sign-in completes, are not used again in that run without asking.
The client does not read the `DisablePasswordSaving` policy, so saving stays available when it is set; Windows refusing to store a credential is reported as an error.

The client saves a generic credential, as `cmdkey /generic` does, which any program running as you can read.
The IronRDP control signs in inside the client, so it needs the password itself and cannot use the domain credential stock `mstsc` saves.
Stock `mstsc` reads a generic credential first, so it uses what this client saves.
For a domain credential, the client asks for the password with the account filled in, and saving it replaces the domain credential.

`/public` remembers nothing: no saved credentials or user name hints are used or saved, no certificate exception is used or stored, the bitmap cache is off, and `Default.rdp` and the recent computers stay unchanged.
The **Computer** box still lists the recent computers.
Both controls are switched to public mode, and a control that refuses it fails the connection.

## Control

The IronRDP control is the default.
Choose the Windows control from the window's system menu with **Use the Windows mstscax.dll**, or with `/engine:mstscax` for one run.
The choice is saved as `Engine` in `preferences.txt` and applies to the next connection.
**About** and the connection information name the control in use.

The client loads `mstscax.dll` by name from the Windows system folder alone and creates the newest client class the library offers.
It keeps the library loaded until every object it created is released, and leaves it mapped for the rest of the process if the library still reports a lock or object.
If the library or its classes are missing, the client says so instead of connecting.

The password goes to both controls through the published `IMsTscNonScriptable` password slot, because the Windows control has no password property to set by name.
The controls are not interchangeable otherwise, and the client adapts to what each one does:

| Behaviour | IronRDP control | Windows control |
| --- | --- | --- |
| Network Level Authentication | Turned on by the client. | Off until the client turns on `EnableCredSspSupport`, which it does, because a server that requires it otherwise fails with disconnect reason 2825. |
| Failure text | The client asks for the failure and shows its own message. | The control never shows a failure itself, and the client shows its description. |
| Rejected credentials | One failure message. | The control asks for the credentials again in a Windows security prompt, and the client reads "Waiting for a response to the security prompt" until it is answered. |
| Connection bar | Drawn by the client. | Drawn by the control. With `/nobbar`, keyboard access keeps the title, minimize, restore and close controls, but not the pin. |

When a control refuses a setting, the client lists it in a message as the session opens, with the error code if the control gives no description.

## Command line

The switches start with `/` or `-`, and the value follows a colon, an equals sign or a space.
A bare argument is an `.rdp` file to open.

| Switch | Effect |
| --- | --- |
| `/v:<computer>` | Connects to the computer without showing the dialog. |
| `/g:<gateway>` | Uses the remote desktop gateway. |
| `/w:<pixels>`, `/h:<pixels>` | Sets the desktop size and opens a window unless `/f` is also given. A lone value takes 800 wide or 600 high for the other, and values clamp to 200–8192. |
| `/f`, `/fullscreen` | Starts in full screen. |
| `/multimon` | Uses all monitors. |
| `/nobbar` | Hides the connection bar in full screen. The Windows control keeps its minimize, restore and close buttons. |
| `/engine:<name>` | Uses `ironrdp` or `mstscax` for this run, over the saved choice. |
| `/edit` | Opens the file in the dialog without connecting. It cannot be combined with `/public`. |
| `/public` | Remembers nothing, as described in [Remembered settings](#remembered-settings), whatever a file or the **Experience** tab asks for. |
| `/prompt` | Asks for credentials even when some are saved. |

The client refuses switches it cannot honour, such as `/admin`, `/span`, `/shadow` and `/control`, with a message and without connecting.
An unknown switch shows the usage text.
The client does not check signatures on `.rdp` files.

## Defaults

- A session is full screen, at the size of the primary screen, in 32 bits per pixel, with smart sizing off and dynamic resolution on.
  Without full screen, the **Display** tab sets the desktop size.
- The connection type is **LAN**, with every experience option on except desktop composition, full-window drag and menu animation.
- The clipboard and printers are redirected.
  Drives, serial ports and smart cards are not.
  Location sharing is off, because the control would otherwise turn it on.
- Remote audio plays on this computer, and audio capture is off.
- The keyboard shortcuts of Windows apply to the remote computer in full screen only.
- Certificate validation uses the `mstsc` default of warning about hosts the control cannot validate.
- The connection bar is shown, and the control is asked to reconnect a dropped connection up to five times.

## Settings the control cannot honour

The control returns `E_NOTIMPL` for many stock `mstsc` settings, so the dialog sets only the ones it accepts.
A control the client cannot wire is dimmed and explained in its tooltip.
A `.rdp` file that asks for an unsupported feature, such as RemoteApp or USB redirection, is opened, and the client names what it will ignore.
A `drivestoredirect` value other than `*` shares no drive and is saved back unchanged.

## Artwork

All artwork is original to this project and is not derived from any Microsoft resource.
`assets\make-icon.py` draws the application icon procedurally, and `python assets\make-icon.py` regenerates `assets\app.ico`, which `crates\ironrdp-mstsc\build.rs` embeds.
The glyphs in the dialog are vector paths drawn in `crates\ironrdp-mstsc\src\art.rs`.
The layout follows the arrangement of the stock dialog, and the labels are short functional names such as **Computer** and **Connect**.
The help and explanatory text is written for this project.

## Limitations

- The client targets Windows x64 only.
- With the IronRDP control, a failed security handshake such as rejected credentials reaches the client as the control's generic text with reason 0, because that control reports no reason for it.
  The Windows control asks for the credentials again in its own prompt instead of ending the connection.
  Accepting and refusing a Windows-control certificate warning were exercised, but independently invalid certificate chains and names were not.
  An embedded connection without a warning does not prove equivalent revocation checking.
- A domain credential saved by stock `mstsc` is not used without typing the password, with either control.
  Credentials saved under the bare computer name or as newer credential types are not read.
- **Allow me to save credentials** lasts for the run and is not written to the `.rdp` file.
- Recent computers are recorded when the sign-in completes, where stock `mstsc` records them when the session ends.
- The client keeps no device-redirection decisions under `...\LocalDevices`, because it does not ask either control to show its redirection warning.
- The policy that makes stock `mstsc` ignore `CertHash` exceptions is not read.
- The IronRDP control keeps its bitmap cache in `%LOCALAPPDATA%\IronRDP\egfx-cache.bin`, not in stock `mstsc`'s `Terminal Server Client\Cache` folder.
- A session on several monitors, a remote desktop gateway and audio capture are passed to the control as asked, and only the single-monitor, direct-connection and playback paths were exercised.
- The connection bar is a window of the client with the IronRDP control, and a window of the control with the Windows control.
- The client's bar does not offer authentication details, USB devices, legacy remote actions, touch-specific sizing or RTL layouts.
  Buttons have accessible names; the pin names its pinned/unpinned state but does not expose UI Automation's TogglePattern.
  Windows 10 rendering, compositor shadows and live system-theme transitions remain unverified.
  Native and Rustolonia glyphs and font rasterization differ.
- Both bars were exercised against a Windows server through pinning, autohide, horizontal movement, both resize ends, minimize/restore, keyboard focus and close confirmation acceptance/cancellation.
  Fresh-process pin persistence was verified with the IronRDP control only.
  Injected virtual-key Pause toggles the IronRDP view but not the Windows view; hardware Pause remains unverified.
- Both controls were exercised with authenticated Windows-server sessions, keyboard/mouse input, local scaling, manual reconnection and server sign-out.
  Replacement by another connection produces one extended-reason-5 notice.
  Authenticated stock `mstsc.exe` comparison remains unverified; these native results use the client's Windows-control backend.
- Clipboard checks cover ASCII, multiline Unicode, clearing, empty files and Unicode-named files in both directions.
  Redirected-drive checks cover reading, creating, verifying and deleting owned files; disabled-drive access remains unverified.
  Clipboard-disabled checks preserve distinct local and remote text.
- Playback was observed through each client's audio render session, with no attributable session at sampled boundaries when playback was disabled.
  Physical-speaker output, server-mode playback and audio capture remain unverified.
  Redirected printer queues and one-page submission were exercised, but printed output was not verified.
- The client asks the control to reconnect a dropped connection and shows the attempts it reports, but neither control's automatic reconnection was exercised.
- Repeated connections with the Windows control retained PAL threads and timer/IME windows after control teardown.
  The cause remains unresolved; process exit removes them.
- The restored window is centred on its current monitor and limited to 80% of its dimensions.
- The check boxes and sliders are the Rustolonia controls, so their drawing differs slightly from the stock dialog.
- A display scale other than 100% is tested only at 125%.

## Development

This directory is a Cargo workspace of its own, because it needs a static C runtime and a prebuilt Rustolonia host that the main workspace does not use.
`cargo xtask ci` does not build it, so check changes from this directory:

```powershell
cargo fmt --all -- --check
cargo clippy --locked --release -p ironrdp-mstsc
```

Both commands need the `RUSTOLONIA_HOST_DIR` and `RUSTOLONIA_NO_DOWNLOAD=1` environment variables that `build-static.ps1` sets.
Point `RUSTOLONIA_HOST_DIR` at the extracted host, which the script leaves in `target\rustolonia-host\<version>-win-x64-static`.

Check initial focus, default Enter and tab navigation against the built executable with PowerShell 7:

```powershell
.\tests\dialog-keyboard.ps1 -Executable .\target\release\ironrdp-mstsc.exe
```

The script uses an empty temporary profile and posts keys only to its own window.
It checks framework focus through UI Automation without typing into the active application or connecting to a server.

Check embedded native cursors from the repository root:

```powershell
cargo test --locked -p ironrdp-activex --lib --no-run
.\client\mstsc\tests\native-cursor.ps1 -TestExecutable <ironrdpax-test-executable>
```

Use the executable path printed by Cargo.
The fixture runs on an inactive private desktop without a connection, shared-desktop input or clipboard access.
It checks decoded shapes, hotspots, alpha/masks, handle cleanup, viewport mapping and unchanged desktop pixels.
It does not establish physical pointer motion or hardware-plane use.

The `ironrdp` crate's `server` example makes a local endpoint for trying both controls.
It stops sending pictures to a client that negotiates audio, so test with `audiomode:i:2` in the `.rdp` file.

[Rustolonia]: https://github.com/Devolutions/rustolonia
