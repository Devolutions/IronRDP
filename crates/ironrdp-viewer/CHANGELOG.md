# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-viewer-v0.1.0...ironrdp-viewer-v0.2.0)] - 2026-12-19

### <!-- 1 -->Features

- Add `--rpc`, which hosts the `ironrdp-agent` RPC endpoint, and read the host name and credentials from `RDP_HOSTNAME`, `RDP_USERNAME` and `RDP_PASSWORD` ([#1545](https://github.com/Devolutions/IronRDP/issues/1545)) ([358ca8d4f3](https://github.com/Devolutions/IronRDP/commit/358ca8d4f382e49251f91243b6d9e5488c2dface))

- Add `--vmconnect`, which opens a Hyper-V VM console, with `--vmconnect-basic` and `--vmconnect-current-user` ([#1503](https://github.com/Devolutions/IronRDP/issues/1503)) ([a7cc067d50](https://github.com/Devolutions/IronRDP/commit/a7cc067d5069cbbcb13bae3e0561c0611da3bcf6)) ([#1771](https://github.com/Devolutions/IronRDP/issues/1771)) ([9a87c26585](https://github.com/Devolutions/IronRDP/commit/9a87c2658547123ef37f6809e60bd1f7b37d9f7a))

- Add `--webauthn` and `--no-webauthn`, which turn WebAuthn redirection on or off ([#1644](https://github.com/Devolutions/IronRDP/issues/1644)) ([66da78bc4e](https://github.com/Devolutions/IronRDP/commit/66da78bc4e6b37a7780dbf9f333234be63d96afb))

- Add `--smartcard`, which redirects Windows smart cards ([#1672](https://github.com/Devolutions/IronRDP/issues/1672)) ([1561a4c327](https://github.com/Devolutions/IronRDP/commit/1561a4c327512a1a3a6c618d4b06dc388fab132f))

- Add `--microphone`, `--audio-input-device`, `--audio-output-device`, `--list-audio-devices` and `--audio-latency`; audio plays compressed over the dynamic audio channels and follows the default output device ([#1790](https://github.com/Devolutions/IronRDP/issues/1790)) ([a06478227e](https://github.com/Devolutions/IronRDP/commit/a06478227e027d60db21a77c32f0ab4be348bbdb)) ([#2203](https://github.com/Devolutions/IronRDP/issues/2203)) ([45b67591e9](https://github.com/Devolutions/IronRDP/commit/45b67591e92930a8c2159c3e70a0ed228a8f7483))

- Add `--egfx`, `--udp` and `--udp-offer`, which choose the graphics pipeline and the RDP-UDP version ([#2013](https://github.com/Devolutions/IronRDP/issues/2013)) ([47b7393400](https://github.com/Devolutions/IronRDP/commit/47b739340059d24b8205f051646047c5a9406ac8))

- Add `--printer`, `--printer-all`, `--printer-queue` and `--printer-default`, which redirect Windows printers, and `--easy-print`, which prints with Easy Print ([#2156](https://github.com/Devolutions/IronRDP/issues/2156)) ([408b86ea91](https://github.com/Devolutions/IronRDP/commit/408b86ea91dc6b953778278ee2ffbd99756688f5)) ([#2177](https://github.com/Devolutions/IronRDP/issues/2177)) ([8575afc308](https://github.com/Devolutions/IronRDP/commit/8575afc308ba7f67fced0b0f61ce07fa4aca5995)) ([#2754](https://github.com/Devolutions/IronRDP/issues/2754)) ([5505178ba6](https://github.com/Devolutions/IronRDP/commit/5505178ba62f46bd930b844191d2e4cfd70e8bbc))

- Add `--camera` and `--camera-raw`, which redirect Windows cameras, and play video optimized remoting ([#2184](https://github.com/Devolutions/IronRDP/issues/2184)) ([0f735b174a](https://github.com/Devolutions/IronRDP/commit/0f735b174a9f48e71c6857d80f30d6c3ca60555b)) ([#2185](https://github.com/Devolutions/IronRDP/issues/2185)) ([ed65759d4a](https://github.com/Devolutions/IronRDP/commit/ed65759d4ac670f661fbacfb5e15d14ea98d9b38))

- Add `--serial` and `--parallel`, which redirect serial and parallel ports ([#2187](https://github.com/Devolutions/IronRDP/issues/2187)) ([850839f475](https://github.com/Devolutions/IronRDP/commit/850839f4756f4efb486a47abb89a93b3b4694a40))

- Add `--drive` and `--drives`, which redirect drives, including drives plugged in during the session, and read `drivestoredirect` from `.rdp` files ([#2178](https://github.com/Devolutions/IronRDP/issues/2178)) ([1de38a2ee5](https://github.com/Devolutions/IronRDP/commit/1de38a2ee55346a577ec28f3706c81dd3f7e8316))

- Transfer files through the Windows clipboard, and support the macOS clipboard ([#2179](https://github.com/Devolutions/IronRDP/issues/2179)) ([b9d1400033](https://github.com/Devolutions/IronRDP/commit/b9d140003323f3ae3cd22f91be556e58ed43322e)) ([#2408](https://github.com/Devolutions/IronRDP/issues/2408)) ([6217a99ae1](https://github.com/Devolutions/IronRDP/commit/6217a99ae1136d0037ee01c53a535bd7e52efb1e))

- Send touch and pen input through MS-RDPEI ([#2198](https://github.com/Devolutions/IronRDP/issues/2198)) ([637f838ea0](https://github.com/Devolutions/IronRDP/commit/637f838ea0e2adcfbfddc94b147958ec672898ff))

- Add `--egfx-cache`, which keeps a persistent bitmap cache for the graphics pipeline ([#2194](https://github.com/Devolutions/IronRDP/issues/2194)) ([52476f3cee](https://github.com/Devolutions/IronRDP/commit/52476f3cee6015ddb04a62e0377b17b33ba78e19))

- Add `--usb` and `--list-usb-devices`, which redirect USB devices ([#2181](https://github.com/Devolutions/IronRDP/issues/2181)) ([35247071a3](https://github.com/Devolutions/IronRDP/commit/35247071a32a718094fc4df1de60e220e3730f4b))

- Run RemoteApp programs in native windows, mirroring the local desktop layout when the `.rdp` file sets no desktop size ([#2201](https://github.com/Devolutions/IronRDP/issues/2201)) ([8668111b70](https://github.com/Devolutions/IronRDP/commit/8668111b703ab220da82702027ad0d5d1ed2bb33)) ([#2597](https://github.com/Devolutions/IronRDP/issues/2597)) ([4397aa6774](https://github.com/Devolutions/IronRDP/commit/4397aa677402458289dcb1b0ad4a8878e73cec09))

- Add `--prop`, which overrides a connection property ([#2247](https://github.com/Devolutions/IronRDP/issues/2247)) ([c58f568711](https://github.com/Devolutions/IronRDP/commit/c58f568711ea30c719812a42607ac978c7513a45))

- Report the local keyboard layout and accept the local input method, opened at the RemoteApp caret ([#2599](https://github.com/Devolutions/IronRDP/issues/2599)) ([3b4c78679d](https://github.com/Devolutions/IronRDP/commit/3b4c78679dbff556f0574a15492ea10448c7a1d0)) ([#2612](https://github.com/Devolutions/IronRDP/issues/2612)) ([e559e69b5a](https://github.com/Devolutions/IronRDP/commit/e559e69b5a536405e5384214cd51d2fd19393ed5))

- Add `--wslg-shared-memory-path`, which presents WSLg windows from shared memory ([#2611](https://github.com/Devolutions/IronRDP/issues/2611)) ([2c1f25d020](https://github.com/Devolutions/IronRDP/commit/2c1f25d0208a1417834e738da0b3aea5de1be1bc))

- Add `--drawing-orders`, which advertises drawing orders ([#2697](https://github.com/Devolutions/IronRDP/issues/2697)) ([06cbafbc45](https://github.com/Devolutions/IronRDP/commit/06cbafbc45684bf7fb8d5b0aaee120a2905678e7))

- Add `--clipboard-dvc`, `--rdpdr-dvc` and `--rail-dvc`, which carry the clipboard, device redirection and RemoteApp over dynamic channels ([#2731](https://github.com/Devolutions/IronRDP/issues/2731)) ([8eb753d4aa](https://github.com/Devolutions/IronRDP/commit/8eb753d4aa5e9fa9a8dbcca35707e92777788373))

- Add `--assistance`, `--assistance-password` and `--assistance-request-control`, which answer a Windows Remote Assistance invitation ([#2756](https://github.com/Devolutions/IronRDP/issues/2756)) ([a316635b78](https://github.com/Devolutions/IronRDP/commit/a316635b78bc37b92fe0e9ddfab9e6310d71b068))

- Add `--twain` and `--twain-scanner`, which redirect TWAIN scanners ([#2766](https://github.com/Devolutions/IronRDP/issues/2766)) ([7457c449ea](https://github.com/Devolutions/IronRDP/commit/7457c449ea17bdd44bf077d0e350460998f682d1))

- Raise the presentation thread priority when the server asks through the RDS extension channels ([#2774](https://github.com/Devolutions/IronRDP/issues/2774)) ([c8d9089574](https://github.com/Devolutions/IronRDP/commit/c8d9089574ac7dd12720c0cbf5f11a0c2c0b4244))

- Add the `teams` feature and `--teams`, which offer the Microsoft Teams media optimization channels and draw the call video ([#2785](https://github.com/Devolutions/IronRDP/issues/2785)) ([59c25aeb59](https://github.com/Devolutions/IronRDP/commit/59c25aeb594761a33041601f6b54f283379233c3))

- Add `--rdpdr-download-dir`, which announces a download-only drive in RPC mode ([#2843](https://github.com/Devolutions/IronRDP/issues/2843)) ([cbc74d3a1f](https://github.com/Devolutions/IronRDP/commit/cbc74d3a1fedef8c2497a7342d2a1b9a05df9f9b))

- Add the `qoiz-zrip` and `qoiz-zstd` features, which choose the zstd implementation for QOIZ ([#2477](https://github.com/Devolutions/IronRDP/issues/2477)) ([1e52787582](https://github.com/Devolutions/IronRDP/commit/1e52787582c0c812e66e49997ee2962d39f456db))

- Follow an RD Connection Broker's server redirection to the session host ([#2208](https://github.com/Devolutions/IronRDP/issues/2208)) ([485657a6ec](https://github.com/Devolutions/IronRDP/commit/485657a6eca682a0356e100a9fda229342861fd7))

### <!-- 4 -->Bug Fixes

- [**breaking**] Use the graphics pipeline with H.264 and AVC444 by default; pass `--egfx=false` to turn it off ([#2199](https://github.com/Devolutions/IronRDP/issues/2199)) ([a0c8c0dc1e](https://github.com/Devolutions/IronRDP/commit/a0c8c0dc1e1296f428092d3158585cfc7d395efb))

- Map navigation keys and native physical key codes to the scan codes RDP expects, on macOS and Linux too ([#1807](https://github.com/Devolutions/IronRDP/issues/1807)) ([f427d8994e](https://github.com/Devolutions/IronRDP/commit/f427d8994e4f68145d6280a913f161abe1d664eb)) ([#1929](https://github.com/Devolutions/IronRDP/issues/1929)) ([a59b609e16](https://github.com/Devolutions/IronRDP/commit/a59b609e16dd20d0a8c45126d844ba17ad535996))

- Exit after the RDP connection ends, instead of hanging ([#1989](https://github.com/Devolutions/IronRDP/issues/1989)) ([33ee8123ec](https://github.com/Devolutions/IronRDP/commit/33ee8123eceeb94157603cbe5bd7d8919cb32b03))

- Close the window gracefully and keep pen device IDs ([#2262](https://github.com/Devolutions/IronRDP/issues/2262)) ([320afb631a](https://github.com/Devolutions/IronRDP/commit/320afb631a79b756191d159b6087113e44b70559))

- Round the DPI scale and resize the session when the scale changes ([#2182](https://github.com/Devolutions/IronRDP/issues/2182)) ([0784fceca8](https://github.com/Devolutions/IronRDP/commit/0784fceca8d1c29cdceda2c74339e13311f0b857))

- Announce local clipboard copies in RemoteApp mode ([#2596](https://github.com/Devolutions/IronRDP/issues/2596)) ([9d756d74d5](https://github.com/Devolutions/IronRDP/commit/9d756d74d52165dcf8b597dd3271d2b4f49d9a71))

- Crop RemoteApp windows from the session image at their desktop position ([#2753](https://github.com/Devolutions/IronRDP/issues/2753)) ([d32bc4b0b6](https://github.com/Devolutions/IronRDP/commit/d32bc4b0b633ac44cfbe08b10681da770da303b1))

- Keep the session size while the window is minimized, instead of shrinking it to 200x200 ([#2750](https://github.com/Devolutions/IronRDP/issues/2750)) ([af09b0800a](https://github.com/Devolutions/IronRDP/commit/af09b0800a53ebd8d10835369e052eb0bc8dbf0c))

- Resize the remote desktop to the window when a new session starts ([#2858](https://github.com/Devolutions/IronRDP/issues/2858)) ([edfa7f3546](https://github.com/Devolutions/IronRDP/commit/edfa7f35466dec5084b4154d525cca2da42f6eac))

- Print error locations in connection and session errors ([#1480](https://github.com/Devolutions/IronRDP/issues/1480)) ([f84cd01450](https://github.com/Devolutions/IronRDP/commit/f84cd01450e18d12838b225859878b311802b805))

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp` public dependency to 0.19

- [**breaking**] Update `ironrdp-daemon` public dependency to 0.2



## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-viewer-v0.1.0)] - 2026-07-10

Initial release.
