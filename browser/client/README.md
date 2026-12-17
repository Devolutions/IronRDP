# Devolutions Browser

A desktop browser window whose pages run in the [IronRDP browser server](../server/README.md). It is an IronRDP
client built on the cross-platform client crates (`ironrdp-client`), with a [Rustolonia](https://crates.io/crates/rustolonia)
(Avalonia) window. The remote desktop fills the window and is updated by dirty rectangles; keyboard and pointer input
goes back as RDP input, keys as scancodes typed with the client's keyboard layout on the server.

The window draws the tab strip, toolbar and address field itself when the server agrees over the NOW-BROWSER virtual
channel, with the server's own chrome (`browser/chrome`), and the remote desktop below it is the page alone. Ctrl+L,
Alt+D, Ctrl+T, Ctrl+W, Ctrl+Tab, Ctrl+R, F5 and Alt+Left/Right stay with the window's chrome. A server that does not
agree within five seconds of connecting, or `--client-chrome=false`, leaves the chrome to the server, which draws it
inside the remote desktop as for any RDP client.

With the chrome, the window also draws over the page:

- the questions pages ask (JavaScript dialogs, leave-page confirmations, permission requests and HTTP sign-in), in a
  card below the chrome; `--client-prompts=false` leaves them to the server, which refuses sign-in;
- the status text, such as a hovered link's target, at the bottom left;
- find in page (Ctrl+F, then Enter or F3 for the next match, Shift for the previous one, Escape to close), at the top
  right;
- the downloads, below the find bar: progress, Pause and Resume, Cancel while one runs or waits for a location, Remove
  and Clear once they end;
- the history of the back and forward buttons, in a menu on a right click;
- a tab's menu on a right click: reload, duplicate, mute or unmute, close;
- a speaker on tabs that play sound, which mutes them, the zoom in the address field while it is not 100%, which resets
  it, the lock or information icon, which shows the page's connection, and a load progress line under the toolbar;
- a page going fullscreen takes the window fullscreen without the chrome, with a note that Escape leaves it.

The server's file panel, where a download is saved and a page's files are chosen, and its printing and passkey offers
stay in the remote desktop.

## Profiles

A profile is a directory holding a browser's data: cookies, site storage, history, site permissions and cache. Profiles
live in `Devolutions\Browser\Profiles` under the user's local data directory (`--data-dir` changes the root):

```powershell
devolutions-browser --profile Work
```

```powershell
devolutions-browser --list-profiles
```

One server uses a profile at a time. Opening a profile starts a server on it, or joins the server already using it,
which `ironrdp-browser.host.json` in the profile names. A server started this way keeps its pages for two minutes after
the last window closes, so reopening the profile brings them back.

## Local connections

On Windows a local server listens on a named pipe whose security descriptor admits only the user who started it, and
which refuses remote clients. TLS and NLA still run inside the pipe: the server generates a password and a self-signed
certificate in its run directory (`Devolutions\Browser\Runs\run-*`), which only that user can read, and the client pins
the certificate instead of trusting it.

On macOS and Linux the client crates have no Unix socket transport yet, so a local server listens on a loopback port the
system picks, with the same generated credentials and pinned certificate.

## Redirected devices

The client offers the server everything the browser uses, as mstsc does with its local resources:

| Device | What pages get |
| --- | --- |
| Clipboard | Copy and paste of text, HTML, images and files in both directions |
| Speakers and microphone | Page sound plays locally; the microphone feeds pages allowed to use it |
| Cameras | Every camera, for pages allowed to use it |
| Drives | Every drive, including drives connected later, and the Downloads folder as its own drive, in the file panel for page uploads, saves and downloads; saves start in the Downloads folder |
| Printers | Every printer, through Easy Print, for Ctrl+P |
| Passkeys and security keys | Web Authentication goes to Windows Hello and the local authenticators |
| Location | The location from Windows location services, for pages allowed to read it |
| Time zone and keyboard layout | Pages see the local time zone; keys type with the local layout |

The server lets no website use the camera, microphone or location unless it is named, and a named website uses them
without asking. Name them when starting a local profile, or `*` for every website:

```powershell
devolutions-browser --allow-media https://meet.example.com --allow-location https://maps.example.com
```

The location is only read while `--allow-location` is given, and Windows must let desktop apps use it (**Settings** >
**Privacy & security** > **Location**). These options take effect when the profile's server starts; a server already
running for the profile keeps the websites it started with. With `--connect`, the remote server decides.

Drives, printers, cameras, passkeys and location are redirected from Windows only. Touch and pen reach pages as mouse
input, because the window toolkit does not tell them apart.

## Remote servers

```powershell
devolutions-browser --connect rbi.example.com:3399 --username browser --password-file password.txt --certificate server.pem
```

## Build

The client is its own Cargo workspace, like the server:

```powershell
cargo build --manifest-path browser/client/Cargo.toml
```

The first build downloads Rustolonia's prebuilt host for the target and verifies its checksum. `--server-bin` points at
the server executable when it is not next to the client, such as the server's bundle:

```powershell
cargo run --manifest-path browser/client/Cargo.toml -- --server-bin browser/server/artifacts/bundle/devolutions-browser-server.exe
```

## Logo

`assets/icon.svg` is the application icon, drawn on the Devolutions product icon grid (a 200-unit rounded square, a
10.417-unit stroke): a browser window whose active tab opens into the page, with the web globe breaking out of its
corner. `assets/logo.svg` adds the two-line wordmark in outlined Open Sans, and `assets/logo-dark.svg` is the same for
dark backgrounds. `assets/icon.ico` holds 16 to 256 pixel renderings of `icon.svg`; the build embeds it in the Windows
executable, and the window loads it from the data directory.
