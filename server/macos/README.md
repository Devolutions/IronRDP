# macOS RDP Server

This experimental server publishes individual macOS applications over RemoteApp or shares the whole main display with `--desktop`.
The operator chooses one mode at startup.
Clients cannot switch modes or fall back to desktop sharing.

It requires macOS 14.2 or later, runs as the logged-in console user, and serves one client at a time.
The server refuses to run as root and disconnects if Quartz can no longer confirm that the server user owns the active console.
These checks do not detect screen lock.
It uses public macOS APIs only: ScreenCaptureKit for capture, Accessibility for window control, and Quartz events for input.

The listener defaults to `127.0.0.1:3389`.
Set `--bind` to a trusted interface only when clients need network access.
Both modes require a TLS identity and check one configured username and password, not macOS accounts or groups.
The credentials file holds the username and password on its first two lines and must have mode `0600`.
Without `--credentials-file`, set `IRONRDP_MACOS_USERNAME` and `IRONRDP_MACOS_PASSWORD`.

## Sharing the desktop

**Anyone with the configured credentials can see the main display and control the logged-in session, including unrelated applications.**
Do not combine `--desktop` with any publication option.

```sh
ironrdp-macos-server --cert cert.pem --key key.pem --credentials-file credentials --desktop
```

Connect with a standard desktop RDP session, without RemoteApp options.
The server sends bitmap updates in logical display points, including the menu bar and Dock.
Add `--native-pixels` for Retina backing pixels or `--show-cursor` to capture the Mac pointer and ask the client to hide its own.
Both options require `--desktop`.
The server maps pointer input back to logical points and accepts frames up to 8192 pixels on each axis.

Desktop sharing requires all [permissions](#permissions) at startup.
When the resolution changes on the same display, the server renegotiates the size and suspends input until it captures a fresh frame.
Reconnect if the client does not support resizing or if the point mapping changes without a frame size change.
Capture failure, permission loss or a change of main display ends the connection.
Restart the server to share a different display.

## Publishing applications

In RemoteApp mode, each published window reaches the client as a RAIL window ([MS-RDPERP]) presented from its own graphics pipeline surface ([MS-RDPEGFX]).
The server never sends a desktop image in this mode.
Clients must negotiate Enhanced RemoteApp (HIDEF), extended Window List support, and the graphics pipeline.
Once the display starts, the client has 30 seconds to send RAIL client information and complete graphics negotiation.
After desktop synchronization, the server disconnects if the graphics channel closes, a write stalls for five seconds, or the frame limit blocks updates for five seconds.
Clients can suspend frame acknowledgements explicitly without stopping updates or accumulating unwritten frames.

A RAIL Execute request must name a published alias.
The server refuses other names with `RAIL_EXEC_E_NOT_IN_ALLOWLIST`.

```sh
ironrdp-macos-server --cert cert.pem --key key.pem \
    --credentials-file credentials --publish textedit=com.apple.TextEdit
```

`--publish ALIAS=BUNDLE_ID` may repeat.
`--publish-test-pattern` adds the `test-pattern` alias, a synthetic window drawn by the server that needs no macOS privacy permission and shows the clicks and key presses it receives.
Launch arguments and the working directory must be empty.
The server accepts only the two Execute flags that expand those empty fields.
If a RAIL reply fails or its write stalls for five seconds, the server disconnects without retrying the launch.
Check the windows after reconnecting before launching the application again.

Applications outlive the connection.
Reconnecting to the same server process restores published windows without another launch.
After a server restart, launch the alias again to attach to a running application.
Use the window IDs in the current RAIL snapshot, not macOS window numbers.
Clients can request a window's bundle identifier to group windows from the same application.
The extended reply includes the process ID and executable name when available.
Document icons are 16×16 and 32×32 pixels, or 32×32 and 48×48 at 150% scale or higher on clients that support high-DPI icons.
Clients can suppress document icons without hiding tray icons.
When the last published window and tray icon disappear, the server waits 20 seconds, then treats the session as closed by the user without logging them out of macOS.
A new window or tray icon cancels the countdown, and a new connection starts without one.

### Launching unpublished apps

**Enable Mac Apps only for clients you trust with the logged-in Mac account.**
Anyone with the server credentials can open applications such as Finder and Terminal and see existing windows of the apps they select.
The alias list does not restrict what they can open through Mac Apps.

Use `--publish-launcher` alone or alongside `--publish` and set `remoteapplicationprogram:s:||launcher` in the RDP file.
This requires the packaged `IronRDPMacServer.app`, not the standalone Cargo binary.
The `package` command in [Development VM](#development-vm) builds and signs the server and its Swift launcher on the Mac without deploying them.

Search by name and press Return to open the first result, or click a result.
Currently running macOS Dock applications appear in a live **Running** section at the top of Mac Apps so you can switch to, reopen, or quit active apps even when they have no visible window.
For an application outside the standard Applications folders, enter its full path, such as `~/Tools/Example.app`.
Opening `||launcher` again brings Mac Apps back to the front.
When shown, Mac Apps tries to move clear of macOS modal panels that can block clicks and scrolling without appearing in RemoteApp.
If a prompt appears later, move the window clear of it or review the prompt on the Mac.

The server shares the windows of the process that Launch Services starts or reopens, not unrelated apps or separate helper processes.
Pass `--publish-running` to automatically adopt all running macOS Dock applications on connect and as they launch, so existing Mac windows appear on the Windows taskbar without selecting each app first.
Apps without a bundle identifier or a capturable window may not appear.
Disconnecting closes Mac Apps but leaves the selected applications running for reconnect.

### Windows taskbar and notification area

On clients that negotiate shell integration, a Dock badge appears as an overlay on the application's document icons.
The server uses labels of up to 260 UTF-16 code units when the Dock item's bundle URL matches a single published process.
It shows up to two characters, `99+` for longer numbers or `!` for other long labels, and sends the full label as the overlay description.
Clearing the Dock badge removes the overlay.

Look in the Windows notification area, including its hidden icons, for menu bar items from launched applications.
Each item uses the application's icon, not the live Mac menu bar artwork.
The server refreshes tooltips and checks for added or removed items once a second.
The published process must expose the item through Accessibility and provide an application icon.
System items and items owned by separate, unpublished helper processes stay on the Mac.

Click an icon to activate it or right-click to request its menu.
If the item has no separate context action, both clicks perform the same action.
Choose a menu command or press Escape to dismiss the menu.
Closing the last document leaves the connection open while a tray icon remains, so you can reopen a document from the tray if the app offers that command.

### Placement and scaling

You can drag documents across the client desktop even when it extends beyond the Mac display.
The server translates pointer positions back to the Mac window and positions owned menus and sheets relative to their document.
Clients that negotiate local move and resize can track the drag locally.
The server defers repaints of the dragged window until you release it, then picks up the latest frame.
Clients that support scaled graphics can show a stretched preview until the replacement image is ready.
Windows Snap positions and resizes a document on the client.
The app and the Mac main display's work area still limit the actual window size.
For example, a snapped window can fill half the client width without reaching the bottom of the screen.
Maximize fits a resizable window to that work area without switching Spaces.
Restore returns a snapped or maximized window to its previous native bounds, even after reconnecting to the same server process.

The monitor with the largest share of the window determines its scale.
The server uses the monitor's desktop scale, then the connection's desktop scale, then 100% if neither is valid.
At 200%, a 620×430-point document occupies 1240×860 client pixels.
Scaling beyond the Mac's backing resolution adds no detail.
RemoteApp accepts up to 16 client monitors within an 8192×8192 virtual desktop and handles live Display Control changes.
Native Windows testing covered one monitor at 200%; mixed-DPI layouts were exercised with a loopback client.

Each visible native window has its own ScreenCaptureKit stream, including background documents.
When the client negotiates EGFX H.264 (`AVC420`), each stream captures 16-pixel-aligned full-range BT.709 NV12 frames at up to 60 frames per second, skips unchanged frames using a pixel digest, and encodes them off-thread with Apple VideoToolbox hardware H.264 onto an `ARgb` EGFX surface.
Each new or resized H.264 window captures its macOS opacity plane once and sends it atomically with the first frame so rounded corners remain transparent across later H.264 updates without per-frame alpha overhead.
Encoded H.264 frames are preserved in order across client backpressure and capped at two frames in flight to keep decode latency low while prioritizing the active window.
Non-H.264 graphics PDUs use ZGFX auto-compression.
Clients without H.264 support and synthetic windows use the BGRA path, which caps windows of at least 1,048,576 capture pixels at 30 frames per second to keep WindowServer responsive to input.
Minimizing a window sends it to the Mac Dock and stops its stream.
If you immediately restore the only document, the server can cancel the pending Dock action and keep the stream running.
When you restore a window, the client can show its last mapped image while the Dock finishes animating.
If macOS rejects the restore, the window returns to the taskbar.
When capture restarts, pointer input resumes after the first fresh frame.
The server holds a scroll during that wait only while the same document stays active and the pointer stays put.
The server never substitutes desktop pixels or screenshots for a missing window frame.
On the BGRA path, the server sends opacity with the first frame and whenever it changes, so rounded corners reveal the windows behind them.
For large vertical scrolls on the BGRA path, the server can ask the client to shift existing pixels and repaint the exposed rows and any other differences in the same frame.
For BGRA windows larger than 60 KiB of raw pixels, the server groups dense changes up to 4K (3840×2160 pixels) into one lossless Planar repaint when the encoded color and opacity fit the write budget.
Otherwise, it sends raw regions of up to 480 KiB each, grouping narrow scrolling columns across rows when they fit in one batch.
If the changes exceed the frame budget, it rotates through horizontal strips so the bottom of the window still updates.
Activating a document asks macOS to make that specific window the application's main window without promoting floating panels or sheets.
Double-clicks and triple-clicks use the Mac's double-click interval.

### Application menus

RemoteApp renders the active application's macOS menu bar in a separate floating RAIL window docked at the top-left of that application's monitor, leaving document windows on zero-copy hardware H.264 without resizing or pixel compositing.
Pass `--no-menu-bar` to hide the floating menu bar.
Click a heading in the bar to open the Mac application's native menu.
Hover over another heading to switch menus, or press Escape or click outside to dismiss the menu.
Release the mouse over the same enabled command you pressed.
If macOS cannot confirm the command or the active application changes, the server ignores the click.
The bar hides automatically when focus moves to a local Windows window and omits the Apple menu and system status items.
Closing an application's last standard window from the Windows taskbar or Alt+F4 asks macOS to terminate the application gracefully (preserving unsaved-document prompts), except for Finder and the Mac Apps launcher.

## Permissions

Capture needs Screen Recording, window control and pointer hit-testing need Accessibility, and input injection needs event-posting permission.
Grant these permissions to the server app bundle under System Settings > Privacy & Security.
`--check-permissions` prints the current state as JSON.
In desktop mode, the server retries a dropped capture callback once within the original five-second deadline.
In RemoteApp mode, launching a real application without Screen Recording fails with `E_ACCESSDENIED` rather than presenting an empty window.
RemoteApp retries interrupted streams and disconnects if a visible window cannot start or resume within five seconds.
An unchanged image does not time out.
The server disconnects rather than omitting windows if more than 16 native windows are visible or one BGRA frame per window would total more than 128 MiB.
Capture queues and repaint history use additional memory.

## Keyboard and mouse shortcuts

RemoteApp forwards physical key positions by default.
Use `--windows-shortcuts` to map common editing shortcuts such as Ctrl+C, Ctrl+V and Ctrl+Z to Command and Ctrl+click to Command+click.
Known standalone terminal apps keep Control, but an embedded terminal inherits its host application's shortcuts.
This option also handles Alt+Space and Alt+F4 when the client forwards the keystrokes instead of sending window commands.
Use Alt+Space for the Windows system menu, separate from the Mac application's menus.
Press R to restore, M to move, S to size, N to minimize, X to maximize, C to close or Q to quit the application.
On clients with local move and resize, choose Move or Size, use the arrow keys, then press Enter to apply or Escape to cancel.

Use `--client-keyboard-layout` to translate printable keys using a matching layout installed on the Mac without switching the Mac's input source.
When the client sends a new keyboard profile, translation follows the layout change.
For German, the server prefers the DIN 2137 layout so AltGr+Q types `@`.
It falls back to the standard Mac German layout if DIN 2137 is unavailable.
Unknown layouts, input method profiles and shortcuts keep their physical key positions.

## Clipboard sharing

Clipboard sharing is off by default.
Enable clipboard redirection on the client and choose what to share in either server mode:

- `--clipboard-text` shares plain Unicode text.
- `--clipboard-rich` includes plain text, HTML, RTF and images.
- `--clipboard-files` independently enables on-demand file and folder transfers without redirecting drives.

**The Mac pasteboard belongs to the entire login, including unpublished apps.**
The client can replace its contents on connection and read copies made on the Mac after the clipboard channel starts.
In a VM, Parallels clipboard sharing can extend that access to the host.

Plain text is limited to 1 MiB including the UTF-16 terminator.
Rich clipboard limits each HTML or RTF representation to 4 MiB and each bitmap to 16 MiB.
A file list can contain up to 1,000 entries, including folders.
An incoming static-channel message over 8 MiB ends the session to bound memory use.
With `--clipboard-rich`, this limit rises to 20 MiB.

## Current limits

Desktop mode shares only the Mac's main display.
RemoteApp sends the Mac cursor shape and hotspot separately from window pixels, scaled to fit 32 by 32 pixels.
The client uses its default pointer if it lacks 32-bit pointer support, macOS supplies no shape, or the server cannot confirm the pointer is over a published app.
In RemoteApp mode, an obscured window can still appear in full on the client.
The server drops clicks and scrolling if it cannot confirm the target process and window at the mapped pointer position.
Move the window clear of the obstruction before retrying.
On disconnect, the server releases held physical keys, Unicode input, and mouse buttons only while it still owns the console.
If the input queue cannot accept a release, the server disconnects the client to trigger that cleanup.
These checks do not isolate the shared desktop: focus and stacking can change between a check and the Quartz event.
RAIL window actions require a unique Accessibility match in both directions.
When visible documents share the same bounds, the server uses their titles to identify a sheet's owner only if all titles are available and exactly one matches.
The server uses the minimized state to distinguish otherwise identical windows and refuses ambiguous actions.
Audio and drive redirection are not implemented.

### Optional RemoteApp features

The server negotiates these [MS-RDPERP] features per connection without changing the shared Mac login's preferences.

| Feature | Behavior and limits |
| --- | --- |
| Window visibility and stacking | Client cloaking suspends capture and input without closing the window. With bidirectional cloaking, hiding and showing a Mac app preserves its window IDs and leaves its tray menu available. Z-order synchronization tracks local and remote activation. |
| Shell integration | [Dock badges and tray icons](#windows-taskbar-and-notification-area) are supported, but not notification balloons, desktop toolbars or separate taskbar thumbnails for document tabs. |
| Client settings | The server uses the work area, taskbar position, mouse button swap and system menu keyboard cues. It does not mirror system-wide settings such as high contrast, text scale or caret blink rate. |
| Language and input | Unicode input and [keyboard layout changes](#keyboard-and-mouse-shortcuts) are supported. The server does not synchronize language bars or input method state, or send Mac input source changes to Windows. |
| Power and screen saver | The server forwards requests from published processes to keep the display awake. It does not report Mac screen saver or lock settings. |

## Starting at login

To generate a loopback-only LaunchAgent, put the signed `IronRDPMacServer.app`, `credentials`, `tls/cert.pem` and `tls/key.pem` in one directory owned by the console user.
Set the credentials and private key to mode `0600` and grant the app its [permissions](#permissions) before enabling login startup.
Run the generator as that user on the target Mac:

```sh
python3 server/macos/packaging/launch-agent.py "$HOME/ironrdp-macos-server" \
    --publish textedit=com.apple.TextEdit > com.devolutions.ironrdp.macos-server.plist
plutil -lint com.devolutions.ironrdp.macos-server.plist
```

Repeat `--publish` for other aliases, use `--publish-launcher` for [Mac Apps](#launching-unpublished-apps), or replace the publications with `--desktop` to share the entire display at login.
The generator prints a plist with absolute paths, not credentials, and installs nothing.
Review it before placing it in `~/Library/LaunchAgents/` for the next graphical login.
Remove the plist to prevent future launches.

## Development VM

[`scripts/parallels-vm.sh`](scripts/parallels-vm.sh) builds the server on the host Mac and runs it in a Parallels macOS guest.
The guest must be running with a console user logged in and Parallels Guest Tools installed.

```sh
server/macos/scripts/parallels-vm.sh run     # build, sign, deploy, and start
server/macos/scripts/parallels-vm.sh status
server/macos/scripts/parallels-vm.sh logs
server/macos/scripts/parallels-vm.sh permissions
server/macos/scripts/parallels-vm.sh stop
```

The default is RemoteApp with TextEdit and the test pattern.
To add [Mac Apps](#launching-unpublished-apps), run these commands on the host and open `launcher.rdp` with `mstsc.exe` on Windows:

```sh
IRONRDP_PUBLISH_LAUNCHER=1 server/macos/scripts/parallels-vm.sh run
IRONRDP_ALIAS=launcher server/macos/scripts/parallels-vm.sh profile > target/macos-server-dev/launcher.rdp
```

To share the whole VM desktop instead, unset `IRONRDP_PUBLISH` and run `IRONRDP_MODE=desktop server/macos/scripts/parallels-vm.sh run`.
Use `start` instead of `run` to switch modes without rebuilding the deployed binary.
Set `IRONRDP_NATIVE_PIXELS=1` or `IRONRDP_SHOW_CURSOR=1` for the corresponding desktop option.
Set `IRONRDP_WINDOWS_SHORTCUTS=1` or `IRONRDP_CLIENT_KEYBOARD_LAYOUT=1` for the corresponding RemoteApp input options.
Set `IRONRDP_CLIPBOARD_TEXT=1`, `IRONRDP_CLIPBOARD_RICH=1` or `IRONRDP_CLIPBOARD_FILES=1` only if you intend to share the [console pasteboard](#clipboard-sharing).

Files reach the guest over `prlctl exec`, so the guest needs neither shared folders nor SSH.
The script signs each build with a stable local certificate, preserving privacy permissions across redeployments.
Signing keys, the TLS identity, and generated credentials stay under `target/macos-server-dev`.
Starting or stopping the server affects only the managed app bundle's process, not other installations with the same executable name.
Multiple matching processes cause an error rather than being terminated together.

Build and check the package from the repository root on macOS:

```sh
cargo build --locked -p ironrdp-macos-server
cargo test -p ironrdp-macos-server
cargo clippy -p ironrdp-macos-server --all-targets -- -D warnings
cargo fmt --all -- --check
python3 server/macos/scripts/test_parallels_vm.py
```

To check clipboard transfers, reconnects and desktop resizing without changing the VM, run the loopback test from a graphical macOS login with `openssl` on `PATH`:

```sh
cargo build --locked -p ironrdp-agent
cargo test --locked -p ironrdp-macos-server agent_loopback -- --ignored
```

The test uses a private agent socket, temporary TLS identity, disposable pasteboard and synthetic display.
It records pointer events instead of posting them to the Mac.

Connect with `ironrdp-agent` through a dedicated endpoint, pinning the generated certificate by its SHA-256 fingerprint.
The example reads the generated password from the private credentials file:

```sh
export IRONRDP_AGENT_KNOWN_CERTIFICATES="$PWD/target/macos-server-dev/known-certificates"
GUEST_IP=10.211.55.3  # Replace with the guest address printed by `status`.
FINGERPRINT=$(openssl x509 -in target/macos-server-dev/tls-cert.pem -noout -fingerprint -sha256 | cut -d= -f2)
ironrdp-agent daemon start --endpoint macos-vm
ironrdp-agent cert --endpoint macos-vm trust "$GUEST_IP:3389" "$FINGERPRINT"
RDP_PASSWORD=$(sed -n '2p' target/macos-server-dev/credentials)
export RDP_PASSWORD
ironrdp-agent connect --endpoint macos-vm --server "$GUEST_IP:3389" --username ironrdp --no-prompt \
    --prop remoteapplicationmode:i:1 --prop 'remoteapplicationprogram:s:||test-pattern' --prop ironrdp_egfx:i:1
unset RDP_PASSWORD
```

For desktop mode, omit all three `--prop` options.
To generate password-free connection files for the current VM address:

```sh
IRONRDP_ALIAS=textedit server/macos/scripts/parallels-vm.sh profile > target/macos-server-dev/remoteapp.rdp
IRONRDP_MODE=desktop server/macos/scripts/parallels-vm.sh profile > target/macos-server-dev/desktop.rdp
```

Set the same clipboard option when generating the profile as when launching the listener.
The files do not change certificate trust.
With `ironrdp-agent connect --rdp-file`, add `--prop ironrdp_egfx:i:1` for RemoteApp.
On Windows 11, open `remoteapp.rdp` with Remote Desktop Connection (`mstsc.exe`) to launch TextEdit.
The server accepts one client at a time, so disconnect `ironrdp-agent` first.
Both modes work with `ironrdp-agent`.
Desktop mode with `mstsc` and authenticated sessions with Windows App and FreeRDP remain unverified.

To check a running listener, disconnect the dedicated daemon's session after pinning the certificate and run:

```sh
python3 server/macos/scripts/check-vm.py remoteapp --endpoint macos-vm
```

Use `desktop` instead for a desktop listener.
The check verifies server rejection of the opposite mode and two fresh connections.
It leaves the daemon disconnected and uses only the synthetic test window in RemoteApp mode.

[MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
[MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx
