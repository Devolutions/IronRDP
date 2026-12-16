# IronRDP browser

Remote browser isolation over RDP: the browser runs in a server, and clients show its pages.

| Directory | Contents |
|---|---|
| [`server/`](server/README.md) | The browser server: Chromium (CEF) served over RDP by `ironrdp-server`, with the NOW-BROWSER virtual channel for clients that draw the browser's interface themselves |
| [`client/`](client/README.md) | Devolutions Browser, a desktop browser window for the server built on IronRDP's cross-platform client crates and Rustolonia, which draws the tabs and toolbar itself and redirects the local clipboard, audio, cameras, drives, printers, passkeys and location |
| [`chrome/`](chrome/src/lib.rs) | The tab strip, toolbar and address field both draw, so the client's chrome looks like the server's |

Each is its own Cargo workspace with its own lock file, so the root workspace does not build CEF or the UI toolkit.
