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
Enter the computer, user name, optional domain and password, then select **Connect**.
The control validates the server certificate and shows its own warning for a certificate it cannot validate.
**Disconnect** ends the session and returns to the form.
Failures appear in a notice in the window.

The control is activated through its class factory inside the process, so nothing is registered in COM.
The password is held in memory only: it is not written to disk, and the form clears it once the connection starts.

## Defaults

- The desktop size is the size of the window area below the toolbar at connect time, at 32 bits per pixel.
- The clipboard is redirected.
  Drives, printers, serial ports and smart cards are not.
- **Play remote audio on this computer** is on by default.
  When it is off, the remote audio is not played.
- Certificate validation uses the `mstsc` default of warning about hosts the control cannot validate.

## Limitations

- The client targets Windows x64 only.
- There is no credential prompt, so the password is required before connecting.
- Resizing the window scales the local view.
  The remote desktop keeps the size it had at connect time.
- The control shows its own dialog for a failed connection, and the client adds a notice.
  The control reports disconnect reason 0 for every failure, so the notice relies on the control's error text to tell failures apart.
- The control keeps location redirection on, and this client has no setting for it.
- The password string is not zeroized after use.
- The control returns `E_NOTIMPL` for many stock `mstsc` settings, so the client sets only the ones listed under Defaults.
- A display scale other than 100% is untested.
- The executable has no icon.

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
