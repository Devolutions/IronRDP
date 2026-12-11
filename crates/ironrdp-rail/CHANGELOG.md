# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [Unreleased]

## [[0.3.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.3.0...ironrdp-rail-v0.3.1)] - 2026-12-11

### <!-- 1 -->Features

- Run RemoteApp programs on the canvas ([#2640](https://github.com/Devolutions/IronRDP/issues/2640)) ([c55dd57dbf](https://github.com/Devolutions/IronRDP/commit/c55dd57dbf5168701a1917bd3dba6da1fd78c90b)) 

  The web client had no RemoteApp mode: it connected with
  `remote_application_mode` off, attached no RAIL channel, and dropped the
  windowing orders and window surfaces the session decodes. It also gave
  the session its window support level only after a
  Deactivation-Reactivation Sequence, so after the first activation the
  session discarded every windowing order; `ironrdp-client` sets it after
  both.
  
  `RailClient`, the client side of the RAIL static virtual channel
  (MS-RDPERP 2.2.2), moves from `ironrdp-client`, which the web client
  cannot depend on, to `ironrdp-rail` as `client::RailClient`, behind the
  default `std` feature; `ironrdp_client::rail` re-exports it, so its
  users keep their paths. Its code and tests are unchanged.
  
  A `remote_app` extension, `{ program, arguments?, workingDirectory? }`,
  starts the session in RemoteApp mode (MS-RDPERP): the connector sets
  `remote_application_mode`, the RAIL channel is attached, and the program
  is launched with a Client Execute PDU (2.2.2.3.1) 250 ms after the
  server's RAIL handshake, as `ironrdp-client` does. An invalid value
  fails `connect` with the reason, before the user is asked for
  credentials. The session sets the window support level after the first
  activation as well, and advertises
  `TS_RAIL_LEVEL_HANDSHAKE_EX_SUPPORTED` (2.2.1.1.1), so the server
  answers with a HandshakeEx PDU (2.2.2.2.3).
  
  The server's windows are composed onto the one canvas, at their places
  on the server's desktop, over black. Each window is placed at its window
  offset, clipped to its window rectangles and stacked by the z-order of
  the last Desktop Information order (2.2.1.3), and drawn from the
  graphics pipeline surface the server maps to it (MS-RDPEGFX 2.2.2.20),
  or else from the desktop image. Only the rectangles that changed are
  composed and painted again. Input needs no translation, and the
  protocol-agnostic `<iron-remote-desktop>` element and the page's fit,
  scale and resize handling are unchanged. Cloaked and minimized windows
  and the server's Z-order marker window (2.2.2.11.1) are not drawn. The
  compositor tracks at most 256 windows and 1,024 window rectangles per
  window, and keeps window surfaces within 256 MiB.
  
  A minimized window has no way back on its own, so the page is given the
  windows a taskbar would show, and commands for them:
  
  - the `rail_windows_callback` extension reports `[{ id, title, state,
  active }]` whenever that list changes, by Windows' taskbar rule: an app
  window, or an unowned window that is neither a tool window nor one that
  cannot be activated, which has an area or is minimized;
  - the `rail_window_command` session extension activates, restores,
  minimizes, maximizes or closes a window (Client Activate PDU and Client
  System Command PDU, 2.2.2.6.1 and 2.2.2.6.3);
  - the `rail_execute` session extension starts another program over the
  open connection, and the `rail_execute_result_callback` extension
  reports each launch's result (2.2.2.3.2).
  
  `iron-remote-desktop-rdp` exposes them as `remoteApp()`,
  `railWindowsCallback()`, `railExecuteResultCallback()`,
  `railWindowCommand()` and `railExecute()`.
  
  Windows are moved and resized on the client, as native clients do
  (1.3.2.5): the client reports `TS_RAIL_CLIENTSTATUS_ALLOWLOCALMOVESIZE`
  and `TS_RAIL_CLIENTSTATUS_WINDOW_RESIZE_MARGIN_SUPPORTED` in its Client
  Information PDU (2.2.2.2.2). When a Server Move/Size Start PDU
  (2.2.2.7.2) arrives for a window dragged with the left button, a move
  draws the window where the pointer takes it and draws again where it
  was, a resize draws the new rectangle's outline within the tracking
  sizes of the last Server Min Max Info PDU (2.2.2.7.1), and the drag's
  pointer moves are kept from the server while keys and other buttons
  still reach it. On release the client sends a Client Window Move PDU
  (2.2.2.7.4) with the new rectangle, its resize margins included
  (2.2.1.3.1.2.1), and then the release. Until the server has moved the
  window, windows drawn from the desktop image leave out where that image
  and the move disagree, so neither a window beneath nor a layered window
  above shows a stale copy of the moved one. A move or resize started from
  the keyboard is left to the server.
  
  After an auto-reconnect the server resends its windows, starting with a
  Desktop Information order with `WINDOW_ORDER_FIELD_DESKTOP_ARC_BEGAN`,
  on which the client discards its windows. Windows can map and fill a
  window's new graphics pipeline surface before that order, and sends a
  window's pixels once, so the surfaces of the windows the resend discards
  are kept, adopted when the server sends the window again, and dropped
  when it sends `WINDOW_ORDER_FIELD_DESKTOP_ARC_COMPLETED` or deletes the
  window.
  
  While no client is connected, Windows gives a session narrower than 800
  or shorter than 600 pixels its 640 x 480 disconnected display, and on
  reconnect its maximized windows stay laid out for 640 x 480 in the
  corner of the desktop. A display change to the same size does not grow
  them, and one sent on the RAIL channel restarts Windows' RemoteApp
  shell. So when the resend completes, the client restores each maximized
  window that stops short of the desktop's right or bottom edge, and
  maximizes it once the server reports it restored.
  
  The graphics pipeline delivers a window's pixels apart from the
  windowing orders, and later still while an H.264 picture decodes, so
  pixels can arrive after the window's Deleted order. They are dropped,
  rather than bringing the window back at the desktop's top-left corner:
  the client keeps the last 64 deleted window IDs, and a window created
  again under one leaves the list.
  
  The future of `connect` is boxed, since the RAIL channel among its
  parameters took it past the `clippy::large_futures` threshold.

### <!-- 4 -->Bug Fixes

- Accept RAIL PDUs from msrdc and WSLg ([#2571](https://github.com/Devolutions/IronRDP/issues/2571)) ([a91ffa5539](https://github.com/Devolutions/IronRDP/commit/a91ffa5539e1f03edc938da58e72288c815b231c)) 

  The decoder rejected RemoteApp PDUs that real peers send, which ended
  the session.
  
  The WSLg compositor echoes the requested program in the Server Execute
  Result with its null terminator. Drop one trailing terminator from
  ExeOrFile and keep rejecting an embedded null or a program name that is
  empty without it.
  
  msrdc 1.2.7214 sends a Client Information PDU with flags 0x3F5, which
  includes GET_APPID_RESPONSE_EX (0x100), a flag the MS-RDPERP 2.2.2.2.2
  table omits. It also sends Toggle Keys and High Contrast system
  parameters carrying Windows TKF_/HCF_ bits that the specification does
  not list. Following STYLE.md, the advertisement masks (client status,
  handshake ex) and the Windows SPI state flags (high contrast, filter
  keys, toggle keys, sticky keys, accent color fields) now keep unknown
  bits on decode and encode, so re-encoding reproduces the wire bytes.
  Execute, language bar and IME fields stay strict.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)
  
  ---------



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.2.0...ironrdp-rail-v0.3.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-rail-v0.1.0...ironrdp-rail-v0.2.0)] - 2026-10-23

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-svc` public dependency to 0.9
