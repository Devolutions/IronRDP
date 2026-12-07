# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.3.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-format-v0.3.0...ironrdp-cliprdr-format-v0.3.1)] - 2026-12-07

### <!-- 4 -->Bug Fixes

- Decode standard CF_DIB bitfields ([#2374](https://github.com/Devolutions/IronRDP/issues/2374)) ([4134dc272f](https://github.com/Devolutions/IronRDP/commit/4134dc272f6baa2fad86cd0301bdf1a7ce895847)) 

  Windows commonly supplies 32-bit `CF_DIB` clipboard images with
  `BI_BITFIELDS` compression and standard BGR masks. Rejecting that layout
  prevents clipboard image pastes.
  
  Validate and skip the three masks before decoding pixels, and include
  them in the validated logical length. Keep non-standard masks and 24-bit
  bitfields unsupported, and preserve RGB and DIBV5 decoding.

- Skip repeated color masks in CF_DIBV5 ([#2556](https://github.com/Devolutions/IronRDP/issues/2556)) ([de06d44ed4](https://github.com/Devolutions/IronRDP/commit/de06d44ed4c792f744c89e160098ac48315d9ac5)) 

  Images copied on Windows and pasted through the Linux or macOS clipboard
  backends came out shifted three pixels to the right, with the end of
  each row wrapped onto the next.
  
  When Windows synthesizes `CF_DIBV5` for a 32-bit `BI_BITFIELDS` bitmap,
  it writes the red, green and blue masks again after the 124-byte header,
  and the pixels follow them. The `BITMAPV5HEADER` documentation allows
  this: it puts the masks in the header, and also says the `bmiColors`
  member contains them. `decode_dibv5` started the pixels right after the
  header, so it read the masks as the first three pixels and dropped the
  last three. `validate_dibv5` came up 12 bytes short as well, which cut
  the end off the clipboard snapshot.
  
  Skip the masks when they follow the header and a complete bitmap still
  follows them. V5 bitmaps without them decode as before. This looks like
  the `CF_DIBV5` counterpart of #2374. Pretty sure it's the same issue as
  mentioned in #2267.
  
  Qt handles the same layout in its [DIB
  reader](https://github.com/qt/qtbase/blob/[[16442559307a1f25e2c95aeaae4ce7fb95d0a34b](https://github.com/Devolutions/IronRDP/commit/16442559307a1f25e2c95aeaae4ce7fb95d0a34b)](https://github.com/Devolutions/IronRDP/commit/[16442559307a1f25e2c95aeaae4ce7fb95d0a34b](https://github.com/Devolutions/IronRDP/commit/16442559307a1f25e2c95aeaae4ce7fb95d0a34b))/src/gui/image/qbmphandler.cpp#L775-L792).

- Accept spaced CF_HTML fragment markers ([#2522](https://github.com/Devolutions/IronRDP/issues/2522)) ([e0922382ee](https://github.com/Devolutions/IronRDP/commit/e0922382ee4ee641044e88befd3613fcc7ac56f9)) 



## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-format-v0.2.0...ironrdp-cliprdr-format-v0.3.0)] - 2026-10-23

### <!-- 1 -->Features

- Add `validate_dib` and `validate_dibv5` to check a `CF_DIB` or `CF_DIBV5` payload and return its length ([#1794](https://github.com/Devolutions/IronRDP/issues/1794)) ([c7766c5a56](https://github.com/Devolutions/IronRDP/commit/c7766c5a56ba668a93737f2ca384fc2b63546376))

- Add `validate_cf_html` to check a `CF_HTML` payload and return its length ([#1794](https://github.com/Devolutions/IronRDP/issues/1794)) ([c7766c5a56](https://github.com/Devolutions/IronRDP/commit/c7766c5a56ba668a93737f2ca384fc2b63546376))

### <!-- 4 -->Bug Fixes

- Reject DIBs with an embedded color profile, a mismatched `biSizeImage`, or truncated pixel data in `dib_to_png` and `dibv5_to_png` ([#1794](https://github.com/Devolutions/IronRDP/issues/1794)) ([c7766c5a56](https://github.com/Devolutions/IronRDP/commit/c7766c5a56ba668a93737f2ca384fc2b63546376))

- Validate the headers, offsets and fragment markers of a `CF_HTML` payload in `cf_html_to_plain_html`, which now rejects payloads missing `Version`, `StartHTML` or `EndHTML` ([#1794](https://github.com/Devolutions/IronRDP/issues/1794)) ([c7766c5a56](https://github.com/Devolutions/IronRDP/commit/c7766c5a56ba668a93737f2ca384fc2b63546376))

- Convert 16-bit and grayscale PNG images correctly in `png_to_cf_dib` and `png_to_cf_dibv5` ([#1877](https://github.com/Devolutions/IronRDP/issues/1877)) ([a59b3b687d](https://github.com/Devolutions/IronRDP/commit/a59b3b687d8ec81cfb79bd6e91e7d3341c866b6b))

### <!-- 7 -->Build

- Raise the minimum supported Rust version to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))

- [**breaking**] Update `ironrdp-core` public dependency to 0.3



## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-format-v0.1.4...ironrdp-cliprdr-format-v0.2.0)] - 2026-05-27

### <!-- 7 -->Build

- Update `ironrdp-core` public dependency to 0.2 ([#965](https://github.com/Devolutions/IronRDP/issues/965)) ([630525deae](https://github.com/Devolutions/IronRDP/commit/630525deae92f39bfed53248ab0fec0e71249322)) 


## [[0.1.4](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-format-v0.1.3...ironrdp-cliprdr-format-v0.1.4)] - 2025-09-04

### <!-- 7 -->Build

- Bump png from 0.17.16 to 0.18.0 (#961) ([21fa028dff](https://github.com/Devolutions/IronRDP/commit/21fa028dffa5f9bb1498b4d48d063ea42929faf5)) 

## [[0.1.3](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-format-v0.1.2...ironrdp-cliprdr-format-v0.1.3)] - 2025-03-12

### <!-- 7 -->Build

- Update dependencies (#695) ([c21fa44fd6](https://github.com/Devolutions/IronRDP/commit/c21fa44fd6f3c6a6b74788ff68e83133c1314caa)) 

## [[0.1.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-format-v0.1.1...ironrdp-cliprdr-format-v0.1.2)] - 2025-01-28

### <!-- 6 -->Documentation

- Use CDN URLs instead of the blob storage URLs for Devolutions logo (#631) ([dd249909a8](https://github.com/Devolutions/IronRDP/commit/dd249909a894004d4f728d30b3a4aa77a0f8193b)) 

