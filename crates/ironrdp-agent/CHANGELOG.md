# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-agent-v0.1.0...ironrdp-agent-v0.2.0)] - 2026-12-19

### <!-- 0 -->Security

- Only the current user can connect to the Windows named pipe of the daemon ([#1482](https://github.com/Devolutions/IronRDP/issues/1482)) ([26821836b7](https://github.com/Devolutions/IronRDP/commit/26821836b78e0670f4a0a41eb7021f6e1c256be4))

### <!-- 1 -->Features

- Add `now` commands, which run programs and scripts on the remote host through the NOW agent ([#1451](https://github.com/Devolutions/IronRDP/issues/1451)) ([405770e2a6](https://github.com/Devolutions/IronRDP/commit/405770e2a6232f506e10f88ab6cb413d6bec7c5b))

- Add `--backend active-x`, which drives an ActiveX control that hosts the agent RPC endpoint ([#1544](https://github.com/Devolutions/IronRDP/issues/1544)) ([c31e43f755](https://github.com/Devolutions/IronRDP/commit/c31e43f755dbf24a302c86ca1ef8ba186d51216e))

- Add `sandbox list`, `sandbox config`, `sandbox start` and `sandbox stop`, and connect to Windows Sandbox over its named pipe with `connect --sandbox-id` or `--sandbox-pipe` ([#1580](https://github.com/Devolutions/IronRDP/issues/1580)) ([39b020343d](https://github.com/Devolutions/IronRDP/commit/39b020343d962962bfbefc89939be64d5c716196)) ([#1671](https://github.com/Devolutions/IronRDP/issues/1671)) ([f3fdb5d565](https://github.com/Devolutions/IronRDP/commit/f3fdb5d5653166bbdd4d3f8aaec26846e2d2d2ec)) ([#2493](https://github.com/Devolutions/IronRDP/issues/2493)) ([7ddb09b8d5](https://github.com/Devolutions/IronRDP/commit/7ddb09b8d5f18fd4b1b0b592cbb3343c5f57d1ca))

- Add `daemon start --rdpdr-drive`, which redirects fixed Windows drives to every session of the daemon ([#1617](https://github.com/Devolutions/IronRDP/issues/1617)) ([b06cd71e0f](https://github.com/Devolutions/IronRDP/commit/b06cd71e0f2845893db2123c8280f4a80e1b5a36))

- Add `type-unicode` and `daemon start --skip-certificate-check` ([#1620](https://github.com/Devolutions/IronRDP/issues/1620)) ([24eb1f62f9](https://github.com/Devolutions/IronRDP/commit/24eb1f62f9aadf36fb6b3b588ecda390fcad2b38))

- Add `rail status`, `rail events`, `rail execute` and `rail wait`, which report RemoteApp events and launch programs ([#1646](https://github.com/Devolutions/IronRDP/issues/1646)) ([77759dca03](https://github.com/Devolutions/IronRDP/commit/77759dca032eb829b5be54a3c44d9be92252cf41)) ([#1655](https://github.com/Devolutions/IronRDP/issues/1655)) ([fe0e86d814](https://github.com/Devolutions/IronRDP/commit/fe0e86d8144364c9d8bcd0597be2372d5bbdf9cf))

- Add `touch`, `touch-tap`, `touch-frame`, `pen`, `pen-tap` and `dismiss-hovering`, which send MS-RDPEI touch and pen input ([#1651](https://github.com/Devolutions/IronRDP/issues/1651)) ([254fa5565d](https://github.com/Devolutions/IronRDP/commit/254fa5565dc82b9f9deadf037ecd044cdea537e3)) ([#1652](https://github.com/Devolutions/IronRDP/issues/1652)) ([51f8738ea1](https://github.com/Devolutions/IronRDP/commit/51f8738ea156daeea292c63bba09d9137791af57))

- Add `daemon start --smartcard`, which redirects Windows smart cards ([#1672](https://github.com/Devolutions/IronRDP/issues/1672)) ([1561a4c327](https://github.com/Devolutions/IronRDP/commit/1561a4c327512a1a3a6c618d4b06dc388fab132f))

- Add `gw-forward`, which forwards TCP through an RD Gateway without an RDP session ([#1714](https://github.com/Devolutions/IronRDP/issues/1714)) ([ac7faecb33](https://github.com/Devolutions/IronRDP/commit/ac7faecb338bb9a7f2f4a097ee8a2d85f944ccfb))

- Add `connect --vmconnect`, which opens a Hyper-V VM console, with `--vmconnect-basic` and `--vmconnect-current-user` ([#1770](https://github.com/Devolutions/IronRDP/issues/1770)) ([e1e2cafea7](https://github.com/Devolutions/IronRDP/commit/e1e2cafea73290e116b348dab3a3864cfe597657))

- Add `clipboard-get` and `clipboard-set`, for text, PNG images, HTML and files ([#1863](https://github.com/Devolutions/IronRDP/issues/1863)) ([3955003dad](https://github.com/Devolutions/IronRDP/commit/3955003dad36f02e6632f88be9d5cd488da9c4c1)) ([#1877](https://github.com/Devolutions/IronRDP/issues/1877)) ([a59b3b687d](https://github.com/Devolutions/IronRDP/commit/a59b3b687d8ec81cfb79bd6e91e7d3341c866b6b)) ([#1878](https://github.com/Devolutions/IronRDP/issues/1878)) ([7442a63af0](https://github.com/Devolutions/IronRDP/commit/7442a63af048e5cebdf13685166b306964c56436)) ([#1899](https://github.com/Devolutions/IronRDP/issues/1899)) ([ed0e12b559](https://github.com/Devolutions/IronRDP/commit/ed0e12b559e155e3f3dfd35b5171c26c3ae2f22f))

- Add `daemon start`, `daemon status`, `daemon stop`, `session list` and `attach`; the daemon starts on demand, and `daemon-start` remains a foreground alias ([#2051](https://github.com/Devolutions/IronRDP/issues/2051)) ([8b059e3255](https://github.com/Devolutions/IronRDP/commit/8b059e32554e8f750c999f0b82f4ff1af20ffb7e))

- Add `connect --remote-guard`, which connects with Remote Credential Guard, and `--restricted-admin`, which connects in Restricted Admin Mode ([#2256](https://github.com/Devolutions/IronRDP/issues/2256)) ([376eb8f566](https://github.com/Devolutions/IronRDP/commit/376eb8f56634e5c92d7137886e62ddeb6bbb280f)) ([#2594](https://github.com/Devolutions/IronRDP/issues/2594)) ([3b38869f57](https://github.com/Devolutions/IronRDP/commit/3b38869f57eea47266fad71dd3343729b62a347a))

- Add `session logoff`, which logs off the remote session through the NOW agent ([#2308](https://github.com/Devolutions/IronRDP/issues/2308)) ([d5e70f02b6](https://github.com/Devolutions/IronRDP/commit/d5e70f02b670dbe79ad7ef47203bfa82d32c16f4))

- Number frames in `status`, and add `wait-frame`, which waits for a newer frame ([#2418](https://github.com/Devolutions/IronRDP/issues/2418)) ([aa969ce6a7](https://github.com/Devolutions/IronRDP/commit/aa969ce6a7970cf5ec51d81228de6d5527255c3e))

- Add `session info`, which reports the session ID, logon status, network characteristics and monitor layout the server sent ([#2437](https://github.com/Devolutions/IronRDP/issues/2437)) ([555f872f0f](https://github.com/Devolutions/IronRDP/commit/555f872f0ff4413c64f4b03bf7c3f4d333e20461)) ([#2447](https://github.com/Devolutions/IronRDP/issues/2447)) ([c759493afa](https://github.com/Devolutions/IronRDP/commit/c759493afaee87659baa5b8d9010c2545d4845b3))

- Add `connect --hvsocket-service-id`, which connects over a Hyper-V socket, and `--wslg-shared-memory-path`, which presents WSLg windows from shared memory ([#2584](https://github.com/Devolutions/IronRDP/issues/2584)) ([27b2082e3d](https://github.com/Devolutions/IronRDP/commit/27b2082e3ddfa118bc6fe16042f8ca0835763ea3)) ([#2586](https://github.com/Devolutions/IronRDP/issues/2586)) ([49d466eee3](https://github.com/Devolutions/IronRDP/commit/49d466eee357628762abfb5b2863eca1d5f0e3f3))

- Add `connect --wait`, which runs as long as the session ([#2587](https://github.com/Devolutions/IronRDP/issues/2587)) ([55dd4ec0a5](https://github.com/Devolutions/IronRDP/commit/55dd4ec0a59522699910a0c3d04eb406af2aabd0))

- Add `connect --plugin`, which loads a dynamic virtual channel add-in by the name mstsc uses ([#2585](https://github.com/Devolutions/IronRDP/issues/2585)) ([441669d2c1](https://github.com/Devolutions/IronRDP/commit/441669d2c1472816436be9c6c489e0d151353eec))

- Add `daemon start --rdpdr-download-dir`, which announces a download-only drive ([#2843](https://github.com/Devolutions/IronRDP/issues/2843)) ([cbc74d3a1f](https://github.com/Devolutions/IronRDP/commit/cbc74d3a1fedef8c2497a7342d2a1b9a05df9f9b))

- Add `rail windows` and `rail window`, which list the RemoteApp windows and activate, close, move or resize them ([#2864](https://github.com/Devolutions/IronRDP/issues/2864)) ([7167db69c8](https://github.com/Devolutions/IronRDP/commit/7167db69c864825075e1d7739aa83c916b08623d))

### <!-- 4 -->Bug Fixes

- [**breaking**] Move the daemon, its RPC protocol and its transports into `ironrdp-daemon` and `ironrdp-rpc`; the agent library no longer exports them ([#1543](https://github.com/Devolutions/IronRDP/issues/1543)) ([dc4692538e](https://github.com/Devolutions/IronRDP/commit/dc4692538e67ca089969879b7c62b69558e128e6))

- Negotiate the NOW agent channel in the background whenever the host opens it ([#2273](https://github.com/Devolutions/IronRDP/issues/2273)) ([4d7663e308](https://github.com/Devolutions/IronRDP/commit/4d7663e3089882964bd5b16a5beca4ae30af191b))

- Retry a daemon probe that a stopping daemon dropped, so `daemon stop` no longer fails on macOS ([#2503](https://github.com/Devolutions/IronRDP/issues/2503)) ([96e5481ab2](https://github.com/Devolutions/IronRDP/commit/96e5481ab24457f63e7c284c828978028b1a4e8d))

### <!-- 6 -->Documentation

- Remove the automatic reconnection claims from the `session info` help ([#2460](https://github.com/Devolutions/IronRDP/issues/2460)) ([6457c5fd28](https://github.com/Devolutions/IronRDP/commit/6457c5fd28259182a151aeffb892fdc3b24b3f24))

- Explain how to sign in with a personal Microsoft account ([#2735](https://github.com/Devolutions/IronRDP/issues/2735)) ([9802e94a42](https://github.com/Devolutions/IronRDP/commit/9802e94a429e51ee6bbb4cf31d658c7ba578bc5f))

### <!-- 7 -->Build

- Update `ironrdp-daemon` dependency to 0.2

- Update `md-5` dependency to 0.11 ([#2793](https://github.com/Devolutions/IronRDP/issues/2793)) ([064c8e2c36](https://github.com/Devolutions/IronRDP/commit/064c8e2c36d6a01a345b34b84cf8f654356105e4))



## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-agent-v0.1.0)] - 2026-07-10

Initial release.
