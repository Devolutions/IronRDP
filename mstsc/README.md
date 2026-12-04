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

The script downloads the static Rustolonia host that matches the tag in `app/Cargo.toml`, checks it against the checksums published with the release, and runs `cargo build --release --locked`.
It then fails unless the executable meets all of these conditions:

- It imports only Windows system libraries and no C runtime library.
- It delay-loads nothing.
- It embeds the common controls version 6 manifest.

The result is `target\release\ironrdp-mstsc.exe`.
The Rustolonia host, the IronRDP control, every native library they need and the C runtime are linked into it.
The Windows control is not: `mstscax.dll` stays a Windows-provided library that the client loads by name at run time.

## Run

Copy `ironrdp-mstsc.exe` anywhere and start it.
The window opens as the connection dialog.
Enter a computer and select **Connect**, or select **Show Options** for the **General**, **Display**, **Local Resources**, **Experience** and **Advanced** tabs.
Windows asks for the account and password in its own credential prompt, so the password is never written to disk and the client does not store it.
The control validates the server certificate and shows its own warning for a certificate it cannot validate.

Settings are kept in `.rdp` files.
**Save As** and **Open** use any file, and **Save** rewrites the file last saved or opened.
The dialog loads `%APPDATA%\IronRDP\mstsc\Default.rdp` at start, so save there to make settings the starting point.
Keys the dialog does not edit survive a save.
The computers you connect to are listed in the **Computer** box.

The client keeps its own state under `%APPDATA%\IronRDP\mstsc\`, separate from the stock client's `Default.rdp`.
`preferences.txt` there holds `ConfirmEnd`, `PinConnectionBar`, `ConnectionBarGeometry` and `Engine`.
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

Closing the window or the client's bar during a session asks for confirmation, then exits.
The Windows control's own close button asks the server to end the session, and the client exits once it ends.
The control asks the client for confirmation only if the server declines that request.
Tick **Don't ask me again** to stop the question, and delete the `ConfirmEnd` line from `preferences.txt` to restore it.

The window's system menu adds **Smart sizing**, **Full screen**, **About** and **Help**.
**F1** opens help, and **Ctrl+Tab** and **Ctrl+Shift+Tab** move between the dialog's tabs.

The **More...**, **Settings...** and gateway dialogs edit a copy of the settings.
**OK** applies the copy, and **Cancel** or closing the dialog discards it.
An invalid gateway name keeps the gateway dialog open and focuses the name box.

A clean server-side sign-out returns to the connection dialog without an error message.
A failed or unexpectedly dropped connection shows one message that names the cause, such as a refused connection, a timeout or a lost connection.
The message always ends with the numeric disconnect and extended reason codes, which are the only detail left when the control cannot describe the disconnect.

Both controls are activated through their class factories inside the process, so nothing is registered in COM.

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
| Smart sizing | Scales evenly with bars at the sides. | Stretches to fill the window, so the aspect ratio can change. |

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
| `/public` | Keeps the bitmap cache off and leaves the list of recent computers untouched, whatever a file or the **Experience** tab asks for. |
| `/prompt` | Accepted for compatibility, because the Windows credential prompt always appears. |

The client refuses switches it cannot honour, such as `/admin`, `/span`, `/shadow` and `/control`, with a message and without connecting.
An unknown switch shows the usage text.
The client does not check signatures on `.rdp` files.

## Defaults

- A session is full screen, at the size of the primary screen, in 32 bits per pixel and with smart sizing on.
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

## Artwork

All artwork is original to this project and is not derived from any Microsoft resource.
`assets\make-icon.py` draws the application icon procedurally, and `python assets\make-icon.py` regenerates `assets\app.ico`, which `app\build.rs` embeds.
The glyphs in the dialog are vector paths drawn in `app\src\art.rs`.
The layout follows the arrangement of the stock dialog, and the labels are short functional names such as **Computer** and **Connect**.
The help and explanatory text is written for this project.

## Limitations

- The client targets Windows x64 only.
- Resizing the window scales the local view.
  The remote desktop keeps the size it had at connect time.
- With the IronRDP control, a failed security handshake such as rejected credentials reaches the client as the control's generic text with reason 0, because that control reports no reason for it.
  A rejected certificate was not exercised with either control.
  The Windows control asks for the credentials again in its own prompt instead of ending the connection.
- The Windows credential prompt cannot save credentials, so **Allow me to save credentials** is dimmed.
- A session on several monitors, a remote desktop gateway and audio capture are passed to the control as asked, and only the single-monitor, direct-connection and playback paths were exercised.
- The connection bar is a window of the client with the IronRDP control, and a window of the control with the Windows control.
- The client's bar does not offer authentication details, USB devices, legacy remote actions, touch-specific sizing or RTL layouts.
  Buttons have accessible names; the pin names its pinned/unpinned state but does not expose UI Automation's TogglePattern.
  Windows 10 rendering, compositor shadows and live system-theme transitions remain unverified.
  Native and Rustolonia glyphs and font rasterization differ.
- The pin's persistence was verified with the IronRDP control only, and the pin of the Windows control's bar was not tried.
  Of that bar's buttons, restore and minimize were seen to leave full screen and to minimize the window.
- The close confirmation of the Windows control's bar was verified only against a local server patched to decline the request to end the session, not against a Windows server.
  The unpatched local `ironrdp-server` accepts the request, so the control ends the session without asking and the client exits.
- Both controls were exercised against a local server through connect, drawing, keyboard and mouse input, resize, smart sizing, full screen, disconnect, connecting again by hand once the server was back, and the message for an unreachable server.
  A clean server sign-out and a server disconnect for insufficient privileges were also exercised with both controls.
  Certificate prompts, clipboard, drive redirection and the Windows control's multiple-monitor, gateway and audio paths were not.
- The client asks the control to reconnect a dropped connection and shows the attempts it reports, but neither control's automatic reconnection was exercised.
- The client does not import the stock `Default.rdp` or its list of recent computers.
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

The `ironrdp` crate's `server` example makes a local endpoint for trying both controls.
It stops sending pictures to a client that negotiates audio, so test with `audiomode:i:2` in the `.rdp` file.

[Rustolonia]: https://github.com/Devolutions/rustolonia
