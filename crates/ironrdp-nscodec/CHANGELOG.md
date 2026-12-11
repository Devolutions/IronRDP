# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.4.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-nscodec-v0.4.0...ironrdp-nscodec-v0.4.1)] - 2026-12-11

### <!-- 6 -->Documentation

- Fix broken MS-RDPNSC spec link in nscodec README ([#2630](https://github.com/Devolutions/IronRDP/issues/2630)) ([093385ccd0](https://github.com/Devolutions/IronRDP/commit/093385ccd05ea9e9bb20130b7cec07e97a7d997e)) 

  The `[MS-RDPNSC]` reference points at a page ID that Microsoft Learn no
  longer serves (404). The spec's root URL resolves to its current landing
  page.
  
  -
  `https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpnsc/68df0993-2c44-4d57-8aef-cdab1c1c43a8`
  →
  `https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpnsc/`
  
  Docs-only change; each new link was checked and loads (HTTP 200).



## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-nscodec-v0.3.0...ironrdp-nscodec-v0.4.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.11



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-nscodec-v0.2.0...ironrdp-nscodec-v0.3.0)] - 2026-10-23

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-graphics` public dependency to 0.10 (with the `encoder` feature, `encode` takes its `PixelFormat`)

