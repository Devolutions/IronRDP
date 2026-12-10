# macOS RemoteApp Server

Experimental RDP server that publishes individual macOS applications as RemoteApp windows.

It runs as the logged-in console user and serves one client at a time.
Each published window reaches the client as a RAIL window ([MS-RDPERP]) presented from its own graphics pipeline surface ([MS-RDPEGFX]); the server never sends a desktop image.
Clients that do not negotiate both RemoteApp and the graphics pipeline are refused.
It uses public macOS APIs only: ScreenCaptureKit for window pixels, Accessibility for window control, and Quartz events for input.

## Publishing applications

A client can launch only the aliases the server publishes; any other program is refused with `RAIL_EXEC_E_NOT_IN_ALLOWLIST`.

```sh
ironrdp-macos-server --bind 0.0.0.0:3389 --cert cert.pem --key key.pem \
    --credentials-file credentials --publish textedit=com.apple.TextEdit
```

`--publish ALIAS=BUNDLE_ID` may repeat.
`--publish-test-pattern` adds the `test-pattern` alias, a synthetic window drawn by the server that needs no macOS privacy permission and shows the clicks and key presses it receives.
The credentials file holds a user name and a password on two lines and must have mode `0600`.
Launch arguments, a working directory, and Execute flags are refused.

Applications outlive the connection.
A client that reconnects finds them as it left them, and launching a running application activates it instead of starting another copy.
When the last published window closes, the server disconnects the client after 20 seconds; it never logs the user out.

## Permissions

Publishing a real application needs Screen Recording, and input and window control need Accessibility.
Grant both to the app bundle under System Settings > Privacy & Security.
`--check-permissions` prints the current state as JSON.
Without Screen Recording, launching a real application fails with `E_ACCESSDENIED` rather than presenting an empty window.

## Development VM

[`scripts/parallels-vm.sh`](scripts/parallels-vm.sh) builds the server on the host Mac and runs it in a Parallels macOS guest:

```sh
server/macos/scripts/parallels-vm.sh run     # build, sign, deploy, and start
server/macos/scripts/parallels-vm.sh logs
server/macos/scripts/parallels-vm.sh permissions
```

Files reach the guest over `prlctl exec`, so the guest needs neither shared folders nor SSH.
The script signs every build with the same local certificate, so privacy permissions survive redeployment.
Signing keys, the TLS identity, and the generated credentials stay under `target/macos-server-dev`.

Connect with `ironrdp-agent` through a dedicated endpoint, pinning the generated certificate in a separate known-certificates store:

```sh
export IRONRDP_AGENT_KNOWN_CERTIFICATES=$PWD/target/macos-server-dev/known-certificates
ironrdp-agent daemon start --endpoint macos-vm
ironrdp-agent connect --endpoint macos-vm --server 10.211.55.3:3389 -u ironrdp -p "$PASSWORD" \
    --prop remoteapplicationmode:i:1 --prop 'remoteapplicationprogram:s:||test-pattern' --prop ironrdp_egfx:i:1
```

[MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
[MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx
