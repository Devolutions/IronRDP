# IronRDP mstsc-style client

A Windows-only Remote Desktop client with a [Rustolonia] window around the in-process `IronRDP.ActiveX` control.
The client drives the control through the same `IMsRdpClient` automation interface that `mstsc.exe` uses.
It builds to one executable that needs no registration, installer or companion files.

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
The Rustolonia host, the control, every native library they need and the C runtime are linked into it.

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

A session opens in full screen by default.
Move the pointer to the top edge of the screen to reveal the connection bar, which can pin itself, minimize, restore and close.
Closing the window or the bar during a session asks for confirmation, then exits.
The window's system menu adds **Smart sizing**, **Full screen**, **About** and **Help**.
**F1** opens help, and **Ctrl+Tab** and **Ctrl+Shift+Tab** move between the dialog's tabs.

The control is activated through its class factory inside the process, so nothing is registered in COM.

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
- The connection bar is shown, and a dropped connection is retried up to five times.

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
- The control shows its own dialog for a failed connection after the client's notice.
  The control reports disconnect reason 0 for every connection timeout, so the notice relies on the control's error text to tell failures apart.
- The Windows credential prompt cannot save credentials, so **Allow me to save credentials** is dimmed.
- A session on several monitors, a remote desktop gateway and audio capture are passed to the control as asked, and only the single-monitor, direct-connection and playback paths were exercised.
- The connection bar is a window of the client, not the control's, and it appears only on the primary screen.
- The window is centred on the primary screen when it leaves full screen, at 80% of that screen.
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

[Rustolonia]: https://github.com/Devolutions/rustolonia
