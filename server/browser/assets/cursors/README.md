# Cursors

Chromium's own cursors, the vector set it draws on ChromeOS, copied unchanged from
`ui/resources/vector/common/pointers/` of the Chromium source at commit
`af8c5e0d7214c0552d8de09ddd62fbd8dce31432`. They are Lottie files; `src/lottie.rs` draws the subset of
Lottie they use, at the client's scale.

Their hotspots, in the files' 25x25 units, come from `kCursorResourceData` in Chromium's
`ui/wm/core/cursor_util.cc` and are listed in `src/cursor.rs`.

Chromium's BSD license, in `LICENSE`, covers these files.
