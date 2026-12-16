# Windows 365 dynamic channel wire formats

No Microsoft Open Specification documents the battery status, power request, screen capture redirection, virtual desktop control, or interactive Entra authentication channels.
This note describes the layouts and rules IronRDP implements for them, following the Windows App 2.0.1485.0 client, so the `oracle: reference` markers in their tests have one place to point to.
This crate implements the first four channels; `ironrdp-client` implements interactive Entra authentication, which needs TLS and an Entra token.

All binary fields are little-endian.

## Battery status redirection

`Microsoft::Windows::RDS::BatteryStatusRedirection`.

### Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `pduType` |
| 2 | 4 | `pduLength`: the whole PDU, header included |

The client rejects a buffer shorter than 6 bytes and a `pduLength` greater than the buffer, then checks each type against a minimum `pduLength`.

### PDUs

| Type | Name | Direction | Length | Body after the header |
| --- | --- | --- | --- | --- |
| 1 | Server ready | server to client | at least 14 | `protocolVersion` u32, `protocolFlags` u32 |
| 2 | Client ready | client to server | 16 | `protocolVersion` `0x00010000`, `protocolFlags` 0, reserved u16 0 |
| 3 | Battery info request | server to client | at least 16 | `batteryState` u32, `batteryLifePercent` u16, `batteryLifeMinutes` u32 |
| 4 | Battery info changed | client to server | 16 | same fields as type 3 |

The client answers a server ready PDU with version 1 whatever the server announced.

### Battery state

`BatteryState::ON_BATTERY`, `NO_BATTERY`, and `AC_POWER` are 0, 1, and 2.
In terms of the Win32 `SYSTEM_POWER_STATUS` fields:

- When `BatteryFlag` is `0x80` (no battery) or `0xFF` (unknown), the state is 1 and the percentage and minutes are 0.
- Otherwise the state is 2 when `ACLineStatus` is 1 and 0 when it is not; the percentage is `BatteryLifePercent`; the minutes are `BatteryLifeTime / 60`, or 0 when `BatteryLifeTime` is `0xFFFFFFFF`.

This crate leaves reading the battery to the embedder.

### Pacing

A battery info request carries the state, percentage, and minutes the server currently shows, and allows the client one update.
The client sends a type 4 PDU, on that request or later when the local battery changes, only when an update is allowed and either:

- no update was sent on this channel yet, or
- the state or the percentage differs from what the server shows.

The minutes alone never trigger an update.
Sending uses up the permission until the next type 3 request.

### RemoteApp

Windows App does not open the channel in RemoteApp sessions.

## Power request redirection

`Microsoft::Windows::RDS::PowerRequestRedirection`.

The header is the same 6-byte type and length as the battery channel.
The client rejects a buffer shorter than 6 bytes and a `pduLength` greater than the buffer.

| Type | Name | Direction | Length | Body after the header |
| --- | --- | --- | --- | --- |
| 1 | Server ready | server to client | at least 14 | `protocolVersion` u32, `protocolFlags` u32 |
| 2 | Client ready | client to server | 14 | `protocolVersion` `0x00010000`, `protocolFlags` 0 |
| 3 | Power request info changed | server to client | at least 10 | `powerRequestFlags` u32 |

The client always answers with version 1, whatever the server announced.

`powerRequestFlags` is at offset 6:

- Bit `0x1` means the Cloud PC holds power requests, and bit `0x2` means it holds none.
- A PDU with neither bit or with both bits is rejected.
- Otherwise Windows App keeps the local system and display awake while bit `0x1` is set.

What Windows App does when the channel closes while requests are held was not determined; this crate reports the requests as released.

## Screen capture redirection

`Microsoft::Windows::RDS::ScreenCaptureRedirection`.

### Header

This channel uses an 8-byte header.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `operationType` |
| 2 | 2 | `flags` |
| 4 | 4 | `payloadLength`: the bytes after the header |

The client rejects a PDU unless it is at least 8 bytes and `payloadLength + 8` equals its size exactly.

### PDUs

| Type | Name | Direction | `flags` | Payload |
| --- | --- | --- | --- | --- |
| 1 | Server ready | server to client | 0 | `protocolVersion` u32, `protocolFlags` u32 |
| 2 | Client ready | client to server | 0 | `protocolVersion` `0x00010000`, `protocolFlags` 0 |
| 3 | Screen capture | client to server | image type | `captureId` u16, image bytes |
| 4 | Save result | server to client | 0 | `captureId` u16, `hresult` u32, `cbFileName` u32, `cbFilePath` u32, file name, file path |

A server ready PDU is accepted only when `flags` is 0, `payloadLength` is 8, and `protocolVersion` is `0x00010000`; only then does the client answer with the client ready PDU and allow uploads.

### Screen capture (type 3)

The header `flags` hold the image type, 1 for PNG and 2 for JPEG, and the payload is the 2-byte capture ID followed by the image, so the PDU is the image plus 10 bytes.
The client rejects an empty image and any upload while the channel is unavailable, and takes capture IDs from a counter that wraps to 0 after `0x7FFF`.

### Save result (type 4)

The client reads:

- `captureId` at offset 8, which must not exceed `0x7FFF`.
- `hresult` at offset 10, `cbFileName` at offset 14, and `cbFilePath` at offset 18.
- The file name at offset 22 and the file path right after it, as UTF-16.

It requires `cbFileName + cbFilePath` to equal `payloadLength - 14`.

## Virtual desktop control

`Microsoft::Windows::RDS::VirtualDesktopControl::Switch`, which Cloud PCs open in Boot and Switch mode.

### Header

Every PDU starts with a 6-byte header, all fields little-endian.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `pduType` |
| 2 | 4 | `pduLength`: the whole PDU, header included |

The client rejects a buffer shorter than 6 bytes and a `pduLength` greater than the buffer.
It checks each type only against a minimum `pduLength` and ignores bytes past the fields it reads.

### PDUs

| Type | Name | Direction | Minimum length | Body after the header |
| --- | --- | --- | --- | --- |
| 1 | Version request | client to server | 20 + URI | `minVersion` u32, `maxVersion` u32, `cbLaunchUri` u32, launch URI |
| 2 | Version response | server to client | 10 | `version` u32 |
| 3 | Switch-to-local request | server to client | 6 | none |
| 4 | Switch-to-local response | client to server | 10 | `hresult` u32 |
| 5 | Switch-to-cloud request | client to server | 6 | none |
| 6 | Switch-to-cloud response | server to client | 10 | `hresult` u32 |
| 7 | Perform local action | server to client | 7 | `action` u8 |

#### Version request (type 1)

The PDU is `2 * (launch URI length) + 20` bytes long:

- `minVersion` `0x00010000` at offset 6 and `maxVersion` `0x00020000` at offset 10.
- `cbLaunchUri` at offset 14: the launch URI's UTF-16 size, including its terminating NUL.
- The launch URI at offset 18, as NUL-terminated UTF-16.

The client sends it as soon as the channel opens.

#### Version response (type 2)

The client reads `version` at offset 6 and accepts versions 1 (`0x00010000`) through 2 (`0x00020000`).
Windows App closes the channel on any other version.
This crate cannot close the channel, so it ignores every later PDU instead (see the README).

#### Switch-to-local request and response (types 3 and 4)

When Windows App hands the switch to its host application, it sends no response.
Otherwise it switches and sends a 10-byte response: type 4, length 10, then the HRESULT of the switch.
`VdcSwitchHandler::switch_to_local_requested` chooses between the two by returning `None` or `Some(hresult)`.

#### Switch-to-cloud request and response (types 5 and 6)

The request is the 6-byte header alone: type 5, length 6.
Sending it needs an open channel but not a negotiated version; without a channel it fails with `E_POINTER`.
The client reads the response's HRESULT at offset 6 and takes no further action on it.

#### Perform local action (type 7)

The client handles type 7 only when `pduLength` is at least 7, a version was negotiated, and the negotiated version is at least `0x00020000`.
It reads the action as the byte at offset 6.

Each action opens a Windows Settings page:

| Value | Action | Settings URI |
| --- | --- | --- |
| 0 | Bluetooth settings | `ms-settings:bluetooth?launchedFromRemoteSession=1` |
| 1 | Sound settings | `ms-settings:sound?launchedFromRemoteSession=1` |
| 2 | Display settings | `ms-settings:display?launchedFromRemoteSession=1` |
| 3 | Account settings | `ms-settings:signinoptions?launchedFromRemoteSession=1` |
| 4 | System settings | `ms-settings:system?launchedFromRemoteSession=1` |

When its host application does not handle local actions, Windows App opens `ms-settings:devices?launchedFromRemoteSession=1` for action 0 alone and fails other actions with `E_UNEXPECTED`.

## Interactive Entra authentication

`Microsoft::Windows::RDS::InteractiveEntraAuth`, through which a session host asks the client for a fresh Microsoft Entra sign-in during the session.
Windows App 2.0.1747.0 runs the same exchange, with the same scenario IDs, on `Microsoft::Windows::RDS::WebSignInRedirection` and no longer listens on the earlier name.
`crates/ironrdp-client/src/interactive_entra.rs` implements it and listens on both names.

### Acceptance

Windows App opens the channel only when interactive Entra authentication is enabled for it, which it is not by default.
Windows App 2.0.1747.0 requires both a nonzero `EnableInteractiveRdsAadAuth` value under the `FeatureFlags` key of its registry settings, in `HKEY_LOCAL_MACHINE` or `HKEY_CURRENT_USER`, and the `.rdp` property `redirectwebsignin`.
Its `msrdc.exe` reads `redirectwebsignin` as an integer that defaults to 0, through the same settings reader it uses for `EnableRdsAadAuth` just before (at 0x140022161), and passes it to the ActiveX control as a `VARIANT_BOOL` property, true when nonzero (at 0x14002c167, failing with `put_Property(TSCSETTING_REDIRECTWEBSIGNIN) failed!`).
`ironrdp-client` leaves the channel off unless the embedder enables it or the `.rdp` property `redirectwebsignin` is set.

### Request

The first message on the channel is plain JSON:

- `version` must be 1; any other value fails with `E_NOTIMPL`.
- `scenario_id` is a GUID string, required, and must be `75cc6d06-3a48-43a1-bcd0-cb46eb8f9aae` or `b419e9ce-25cd-44bc-8da5-6ff75edd1e28`. Any other GUID fails with `E_NOTIMPL`. The client does not otherwise use the ID.
- `username_hint` is optional.

A request that is not a JSON object or lacks `scenario_id` fails; `ironrdp-client` reports both as `E_INVALIDARG`.

### TLS

After the request, the client runs a TLS handshake inside the channel as the TLS client.
Every later message on the channel goes through that TLS layer.

### Server certificate

The common name (OID `2.5.4.3`) of the server's TLS certificate is the session host's Entra device ID.

Windows App requires the certificate to chain to one of the tenant's Entra P2P root certificates, and fails with `E_ACCESSDENIED` when it does not or when the device ID or the roots are missing.
`ironrdp-client` checks once the token is granted, because the embedder supplies the roots with the token.

### Token and RDS AAD exchange

The client asks for an Entra token for the session host's device, with `username_hint`, when present, as the user name, bound to the session's proof-of-possession key.
The exchange inside TLS is then the RDS AAD Auth exchange of [MS-RDPBCGR] section 5.4.5.4.1: the server sends `ts_nonce`, the client sends `rdp_assertion`, and the server answers with `authentication_result`.

### Errors

On any failure, the client sends `{"error_code": <HRESULT>}` and closes the channel.
The message goes through TLS once the handshake has completed and is plain before it.
Whether the HRESULT is written signed was not determined; `ironrdp-client` writes it as a signed 32-bit integer.

## Boot and Switch launch modes

Windows App launches a Cloud PC in Windows 365 Boot mode or Switch mode through `msrdc.exe`.
`boottocloud` and `fastswitch` are not `.rdp` properties: they are values of the `LaunchPartnerMode` launch parameter that Windows App passes to `msrdc.exe`.
Addresses below are in `msrdc.exe` and `rdclientax.dll` of Windows App 2.0.1747.0.

### Selecting the mode

The launch parameter parser (`msrdc!sub_140011C10`) reads the keys `LaunchSource` (an integer, at offset 2684 of its output), `LaunchPartnerId`, `LaunchPartnerMode`, `LaunchUri` and `LaunchPartnerVersion`.
Its WPP errors name the fields `_CMD.szLaunchPartnerMode` and `_CMD.szLaunchUri`.
The connection settings object (`??_7MSRDCConnectionSettings@@6B@`, vtable at `0x1401e10d8`) copies them (`sub_14003AE00`, traced as `szLaunchPartnerMode` and `szLaunchUri`) and answers the mode through three virtual methods:

| Slot | Function | Name given here | True when |
| --- | --- | --- | --- |
| `0x50` | `sub_14001EA50` | IsBootToCloud | `LaunchSource` is 5, `LaunchPartnerMode` equals `boottocloud` under `_wcsicmp`, and `LaunchUri` is not empty |
| `0x58` | `sub_14001EAB0` | IsFastSwitch | the same, with `fastswitch` |
| `0x60` | `sub_14001EB30` | blended settings | neither of the above, `LaunchUri` is not empty, and `CanUseCloudPCProviderAPI` succeeds |

Slot `0x78` returns `LaunchUri`.
The strings `boottocloud` (`0x1401daf70`) and `fastswitch` (`0x1401daf88`) have no other references in `msrdc.exe`, and neither name appears in the `.rdp` property tables of either binary.
In `rdclientax.dll` their only reference (`sub_18061FA20`, connection diagnostics) sets a diagnostics flag when the launch source is 5 and the partner mode is either value.

### Settings passed to the ActiveX control

The settings loader (`msrdc!sub_1400284A0`, slot `0x18`) fills a `cloudPCParams` structure and passes it to `IMstscAxInternal::SetPartnerLaunchParameters` (traced as `spAxInternal->SetPartnerLaunchParameters failed!`).
`rdclientax!sub_1800F1800` stores its fields as core properties:

| Field | Value | Core property |
| --- | --- | --- |
| `fBootOrSwitchMode` | IsBootToCloud or IsFastSwitch | `IsBootOrSwitchMode` (`TS_PROP_CORE_BOOT_OR_SWITCH_MODE`) |
| `fFastSwitchMode` | IsFastSwitch | `IsFastSwitchMode` (`TS_PROP_CORE_FAST_SWITCH_MODE`) |
| `fBootMode` | IsBootToCloud | `IsBootMode` (`TS_PROP_CORE_BOOT_MODE`) |
| `fEnableBlendedSettings` | slot `0x60` | `EnableBlendedSettings` (`TS_PROP_CORE_ENABLE_BLENDED_SETTINGS`) |
| `szLaunchUri` | `LaunchUri` | `LaunchUri` (`TS_PROP_AVD_LAUNCH_URI`), set when the launch is Boot or Switch, blended, or `EnablePerformSettingsAction` is set |

In Boot or Switch mode it also creates the Cloud PC provider (`InitializeCloudPCProvider failed.`), through which Windows App reports the connection state and obtains sign-in tokens with its UI (`cloudPCParameters.fBootOrSwitchMode is true, we are in a B2C/Switch session`, `rdclientax!sub_18006EDF0`).

In either mode the loader then sets, on the ActiveX control:

- `ConnectionBarShowRestoreButton`, `ConnectionBarShowMinimizeButton`, `ConnectionBarShowPinButton` and `PinConnectionBar` to false;
- the extended properties `AutoHideConnectionBar`, `HideLockButtonOnConnectionBar`, `HideCloseButtonOnConnectionBar` and `SilenceScreenReaderSessionWindowAnnouncement` to true.

It sets the extended property `BootToCloudMode` (`UTREG_BOOT_TO_CLOUD_MODE`) to IsBootToCloud.
`rdclientax!sub_180313F50` reads it into the keyboard hook, where it enables four local Alt shortcuts (`sub_180329370`); which keys they are was not determined.

### Virtual desktop control channel

When `Microsoft::Windows::RDS::VirtualDesktopControl::Switch` opens (`rdclientax!sub_1804872B0`, `OnChannelOpened`), `sub_180487A80` reads `IsBootOrSwitchMode`, `EnablePerformSettingsAction` and `EnableBlendedSettings`.
When all three are false it closes the channel and logs `Client Failed Compatility Mode Validation`.
Both modes therefore accept the channel.

### Switch mode only

- **Redirection policy.** `msrdc!sub_140031590` calls `ApplyFastSwitchSettingsOverrides` (`sub_14003B1B0`, its only caller) only when slot `0x58` is true; see [the policy](#boot-and-switch-redirection-policy).
- **Activation.** On `WM_ACTIVATE` with `WA_ACTIVE` (`msrdc!sub_14005C160`) the session window calls `SignalSwitchToCloudPC` (traced as `WM_ACTIVATE(WA_ACTIVE) in SwitchMode to SignalSwitchToCloudPC`, `sub_140054950`). In `rdclientax`, `sub_180104C50` gets the virtual desktop control and calls its switch-to-cloud request (`OnSwitchToCloudPCRequest failed`); the link from one to the other was inferred from these strings.
- **Close.** Closing the window skips the shutdown confirmation (`In Fast Switch mode, suppressing disconnect UI.`, `sub_14005B410`).
- **Disconnect.** `FinishDisconnect` (`sub_140057030`) calls `FinishDisconnectForSwitchMode` (`sub_1400572D0`), which reports the disconnection to the Cloud PC provider and keeps the window, instead of posting `WM_CLOSE`.
- **Manual reconnect.** `OnRelaunchConnection` (`sub_14005E2D0`) recreates the switch window (`SessionManager DestroyAndRecreateSwitchHwndIfNeeded`) and registers it with the Cloud PC provider under the launch URI with `&remoteDesktopTimeOut=6` appended (`sub_14004B800`).

### Boot mode only

- **Disconnect errors.** `OnDisconnected` (`msrdc!sub_1400562F0`) forces `shouldPopError` to 0 when slot `0x50` is true, so no disconnection error dialog is shown.
- **Manual reconnect.** `OnRelaunchConnection` registers the session window with the Cloud PC provider under the unchanged launch URI.

In neither mode does `OnDisconnected` bring the disconnection dialog's owner window to the foreground, which it does for ordinary launches.

### IronRDP

`ironrdp-client` reads the mode with `CloudPcLaunchMode::from_partner_mode` and takes it from `ConfigBuilder::with_cloud_pc_launch_mode`.
It applies the redirection policy to Switch launches only; the virtual desktop control channel still needs `ConfigBuilder::with_virtual_desktop_switch`.
The connection bar, window and Cloud PC provider behaviour belongs to the embedder.

## Boot and Switch redirection policy

This is local configuration rather than a channel: Windows App 2.0.1747.0 applies it when it launches a Cloud PC in Switch mode, and not in Boot mode (see [Switch mode only](#switch-mode-only)).
`crates/ironrdp-client/src/cloud_pc_policy.rs` implements it.

For each row below, Windows App reads a `REG_DWORD` named in the row from `HKEY_CURRENT_USER\Software\Microsoft\Windows NT\CurrentVersion\CloudPCSettings`.
A value of 0 turns that redirection off, whatever the connection file asks for: Windows App clears the matching settings and empties the matching device list.
Any other value, or a missing value or key (`ERROR_FILE_NOT_FOUND`), leaves the redirection as the connection file sets it.
Any other error reading a value, such as a value of another type, fails the launch.

| Value | Redirection turned off |
|---|---|
| `AllowClipboardRedirection` | Clipboard |
| `AllowPrinterRedirection` | Printers |
| `AllowLocalHardDriveRedirection` | Drives, and the `drivestoredirect` list |
| `AllowMicrophoneRedirection` | Audio capture, and the capture device |
| `AllowLocationRedirection` | Location |
| `AllowCameraRedirection` | The `camerastoredirect` list |
| `AllowSmartCardRedirection` | Smart cards |
| `AllowUSBPortsRedirection` | USB devices, and the `usbdevicestoredirect` list |
| `AllowCOMPortsRedirection` | Serial and parallel ports (`RedirectCOMPorts`, which `rdclientax.dll` checks before enumerating both `COM` and `LPT` ports) |

### IronRDP in Switch mode

`ironrdp-client` applies the policy to the configuration it builds, with two additions for devices a connection file does not list.
`AllowLocalHardDriveRedirection` set to 0 also drops the drives an embedder's RDPDR backend factory supplies, and the drives it would connect later.
`AllowPrinterRedirection` set to 0 also turns off Easy Print.
The policy applies to every launch the configuration marks as Switch, whether or not it carries a launch URI, while Windows App treats a launch as Switch only with a nonempty `LaunchUri` ([Selecting the mode](#selecting-the-mode)).

## Not verified

- No layout has been checked against a live Cloud PC session, and no interactive Entra exchange has been run against a live session host.
- Whether the server NUL-terminates the save result's file name and path was not determined, so the decoder drops trailing NULs.
- Windows App shares its screen capture counter across the whole process and its starting value was not determined; each `ScreenCaptureClient` starts at 0.
- What the server does with the launch URI in the virtual desktop control version request was not determined.
- Where Windows App obtains the tenant's Entra P2P root certificates was not determined.
- What the two interactive Entra authentication scenario IDs mean is not documented.
- What `LaunchSource` 5 denotes, where Windows App gets the launch parameters it passes to `msrdc.exe`, and what the Cloud PC provider does with `remoteDesktopTimeOut` were not determined.
- What the Boot and Switch window changes on `WM_DISPLAYCHANGE` (`msrdc!sub_14005C160` starts timer `0x303B` in either mode) was not determined.
- Two further settings cleared by the smart card and microphone rows of the Boot and Switch redirection policy were not identified; `ironrdp-client` turns off only the redirections in the table.

[MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
