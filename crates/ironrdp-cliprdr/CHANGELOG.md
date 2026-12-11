# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.9.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.9.0...ironrdp-cliprdr-v0.9.1)] - 2026-12-11

### <!-- 4 -->Bug Fixes

- Harden Windows native clipboard and file lock lifetime ([#2267](https://github.com/Devolutions/IronRDP/issues/2267)) ([3f9a1149b3](https://github.com/Devolutions/IronRDP/commit/3f9a1149b3f4d5d288106d1f8c502b5f4215276b)) 

  Retain incoming locked file-list snapshots until the peer sends
  \UnlockClipboardData\ per \[MS-RDPECLIP]\ §3.1.5.3.2 instead of expiring
  them on upload inactivity (evicting the oldest lock and notifying
  \on_unlock\ if \MAX_LOCKED_FILE_LISTS\ is exceeded), and reject unknown
  or released lock IDs instead of falling back to the current unlocked
  clipboard.
  
  On Windows, omit synthesized \CF_DIBV5\ when \CF_DIB\ precedes it in
  \EnumClipboardFormats\ to avoid Windows' corrupting \BI_BITFIELDS\
  DIB-to-DIBV5 conversion, fail displaced \FormatDataRequest\ entries when
  retry coalescing replaces a deferred event or a newer
  \FormatDataRequest\ arrives, initialize \window_is_active\ from the
  foreground window process so background clipboard hosts report clipboard
  changes without waiting for an activation message, and clear
  \SetLastError(ERROR_SUCCESS)\ before registering delayed rendering with
  \SetClipboardData(format, None)\.
  
  ---------

- Keep a download's lock across local copies ([#2399](https://github.com/Devolutions/IronRDP/issues/2399)) ([6b32516dde](https://github.com/Devolutions/IronRDP/commit/6b32516dde360b2dadac74db8a7ab72d5b8ade2c)) 

  Initiating a local file copy released every outgoing lock, so a download
  still pulling files from the remote failed as soon as the user copied
  files locally. Locks exist to keep File Stream data available after a
  clipboard change ([MS-RDPECLIP] 2.2.4.1).
  
  A lock is now kept when a FileContentsRequest under it is still
  outstanding, or when its last request or response was within the last 10
  seconds, which covers the gap a download leaves between two sequential
  requests. A kept lock expires without being reported through
  `on_outgoing_locks_expired`, which is for a remote clipboard change and
  on which backends such as the daemon abort the download. The timeout
  sweep releases it, and reports it through `on_outgoing_locks_cleared`,
  once nothing under it is outstanding and it has been quiet for 10
  seconds; the transfer timeout and the maximum lock lifetime still bound
  it. Idle locks are still unlocked before the FormatList.
  
  A FileContentsResponse now also counts as activity on its lock, so
  inactivity is measured from a download's last response rather than its
  last request.

- Bound incoming clipboard format lists ([#2346](https://github.com/Devolutions/IronRDP/issues/2346)) ([1720fa1958](https://github.com/Devolutions/IronRDP/commit/1720fa1958c91f5fe57a08f8a68dcc286a57f596)) 

  A remote clipboard offer can contain enough entries or long names to
  make the receiver spend substantial time decoding formats and allocating
  strings before the backend can select one.
  
  On receipt, the client and server take the first 1024 formats in wire
  order and stop earlier if a name exceeds 1024 UTF-16 code units or ANSI
  bytes, excluding its terminator. The receiver acknowledges the offer and
  delivers the retained prefix to the backend, including an empty list if
  the first name exceeds the limit. Formats beyond the cutoff are
  unavailable for that copy. An oversized first offer follows the normal
  successful clipboard handshake.
  
  The limits apply when dispatching a remote offer. Direct callers of
  `FormatList::get_formats` retain full-list decoding, and malformed data
  encountered within the retained prefix follows the existing decode-error
  path.

- Truncate short format names that do not fit ([#2621](https://github.com/Devolutions/IronRDP/issues/2621)) ([a17d9355a8](https://github.com/Devolutions/IronRDP/commit/a17d9355a837bc0be5ab63d7f58e3035a70b867b)) 

  When the peer does not offer long format names
  (`CB_USE_LONG_FORMAT_NAMES`), each name in a Format List PDU is a
  32-byte null-terminated block. MS-RDPECLIP 2.2.3.1.1.1 says a name that
  does not fit "MUST be truncated". The encoder returned an encode error
  instead, and ironrdp-client ended the session on it:
  
  ```
  Active session error: [CLIPRDR] ... initiate_copy ... encode error, caused by: [Encode string (UTF-16)] not enough bytes provided to encode at offset 4: received 32 bytes, expected 48 bytes
  ```
  
  Found while running ironrdp-viewer as the WSLg client with stock Weston,
  which offers only short names. The viewer disconnected as soon as the
  Windows clipboard held a format whose name runs past 15 UTF-16 units,
  and WSLGd gave up restarting it. IronRDP's own server offers long names,
  so this never showed against it.
  
  ## Changes
  
  - Short format names are cut to 15 UTF-16 units or 31 ANSI bytes before
  the terminator, between characters: a surrogate pair or UTF-8 sequence
  that would cross the end is dropped whole.
  - Each entry is written into its own 36 bytes. The cursor used to span
  the rest of the buffer, so a long name in an earlier entry spilled into
  the next one instead of failing.
  
  ## Testing
  
  - New tests in `ironrdp-testsuite-core` (clipboard):
  - long names truncate in both encodings, and the entries after them keep
  their IDs and names;
    - truncation never splits a character.
    - Both fail on master with the error above.
  - All 252 clipboard tests pass. fmt and clippy are clean.
  - End to end: ironrdp-viewer with this fix stays connected to WSLg's
  Weston and presents its windows.
  
  🤖 Generated with [Claude Code](https://claude.com/claude-code)



## [[0.9.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.8.0...ironrdp-cliprdr-v0.9.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11

- [**breaking**] Update `ironrdp-svc` public dependency to 0.10



## [[0.8.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.7.0...ironrdp-cliprdr-v0.8.0)] - 2026-10-23

### <!-- 1 -->Features

- Add the `chunked_fetch` module, whose `ChunkedFetch` state machine fetches a whole remote file through a sequence of file contents requests ([#1742](https://github.com/Devolutions/IronRDP/issues/1742)) ([58bcbaf572](https://github.com/Devolutions/IronRDP/commit/58bcbaf572d1c75c40daec3921ec217a811c25a4))

- Add the `loop_detector` module, whose `LoopDetector` lets a backend detect clipboard content echoed back between the local and remote clipboards ([#1739](https://github.com/Devolutions/IronRDP/issues/1739)) ([4556adcd98](https://github.com/Devolutions/IronRDP/commit/4556adcd985f491bddfef8099638141dce037ff3))

- Add `Cliprdr::is_ready` to tell whether the clipboard channel finished its initialization ([#2179](https://github.com/Devolutions/IronRDP/issues/2179)) ([b9d1400033](https://github.com/Devolutions/IronRDP/commit/b9d140003323f3ae3cd22f91be556e58ed43322e))

- Expose `MAX_LOCKED_FILE_LISTS` so backends keeping per-lock state can use the same bound ([#2179](https://github.com/Devolutions/IronRDP/issues/2179)) ([b9d1400033](https://github.com/Devolutions/IronRDP/commit/b9d140003323f3ae3cd22f91be556e58ed43322e))

### <!-- 4 -->Bug Fixes

- Notify the backend through `on_file_contents_response` with an error response when `Cliprdr::request_file_contents` rejects a request, so the caller waiting on that stream is not left hanging ([#1980](https://github.com/Devolutions/IronRDP/issues/1980)) ([124406d881](https://github.com/Devolutions/IronRDP/commit/124406d881af377cb339e8c131831f69e3cf7e45))

- Match format data responses to requests in the order they were sent, so a second paste or a format list arriving before a response no longer misroutes it, for example parsing text as a file list; once 64 requests are unanswered, `Cliprdr::initiate_paste` fails locally with an error passed to `on_format_data_response` ([#2053](https://github.com/Devolutions/IronRDP/issues/2053)) ([cd5739d129](https://github.com/Devolutions/IronRDP/commit/cd5739d1299aefd22eb38b206cd73222b37bfff4))

- Validate a file contents request carrying a `clipDataId` against the remote file list its lock covers, instead of the current remote file list ([#1981](https://github.com/Devolutions/IronRDP/issues/1981)) ([a765306172](https://github.com/Devolutions/IronRDP/commit/a7653061725cc28df01b155b8e3d104a511df163))

### <!-- 7 -->Build

- Raise the minimum supported Rust version to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.10

- [**breaking**] Update `ironrdp-svc` public dependency to 0.9



## [[0.7.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.6.0...ironrdp-cliprdr-v0.7.0)] - 2026-07-10

### <!-- 1 -->Features

- Dispatch initiate_file_copy via ClipboardMessage ([#1388](https://github.com/Devolutions/IronRDP/issues/1388)) ([b6325f9ea6](https://github.com/Devolutions/IronRDP/commit/b6325f9ea6900a84643b4415f9ebc7b1010cf3cd)) 

  Extends the CLIPRDR backend-facing API to properly support offering clipboard file lists (so later FileContentsRequests can be serviced) by introducing ClipboardMessage::SendInitiateFileCopy(Vec<FileDescriptor>) and wiring it through the in-tree ClipboardMessage dispatchers.

### <!-- 4 -->Bug Fixes

- Release outgoing locks before initiating a file copy ([#1375](https://github.com/Devolutions/IronRDP/issues/1375)) ([5d534f10a6](https://github.com/Devolutions/IronRDP/commit/5d534f10a6f62ac7a860521b4e95c8c47b754612)) 

- Lower verbosity of routine logs in library crates ([c36032f91b](https://github.com/Devolutions/IronRDP/commit/c36032f91b27390a2cd34bfb300cfbe099d847a9)) 

  Library crates should not emit info! for routine, repeating operations;
  that floods the default logs of the final consumer, which owns the
  verbosity decision. Reserve info! for rare connection/session lifecycle
  milestones, debug! for significant one-off events, and trace! for the
  fine-grained detail only needed when nothing else explains a problem.

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.9

- [**breaking**] Update `ironrdp-svc` public dependency to 0.8



## [[0.6.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.5.0...ironrdp-cliprdr-v0.6.0)] - 2026-05-27

### <!-- 1 -->Features

- [**breaking**] Implement clipboard file transfer support ([#1166](https://github.com/Devolutions/IronRDP/issues/1166)) ([c98a8fb774](https://github.com/Devolutions/IronRDP/commit/c98a8fb7741986e9afef00cb5615250c963a7fa9))

  Add end-to-end clipboard file transfer (upload and download) across the
  CLIPRDR channel per MS-RDPECLIP. Automatic clipboard locking: when
  `FileGroupDescriptorW` is detected in a FormatList, the processor
  automatically sends Lock PDUs and manages the lock lifecycle (expiry,
  cleanup, Unlock PDUs) internally.

  New `CliprdrBackend` methods (with default implementations):
  `on_remote_file_list()`, `on_file_contents_request()`,
  `on_outgoing_locks_cleared()`, `on_outgoing_locks_expired()`, and
  `now_ms()` / `elapsed_ms()` for timeout tracking. New `drive_timeouts()`
  method for callers to invoke periodically. Comprehensive path
  sanitization to protect against path traversal attacks.

  Breaking changes folded in: removed `ClipboardMessage::SendLockClipboard`
  and `SendUnlockClipboard` variants (lock/unlock is now managed
  internally); renamed `FileContentsFlags::DATA` to `RANGE` (matches
  MS-RDPECLIP 2.2.5.3 terminology); changed `FileContentsRequest::index`
  from `u32` to `i32` (per spec); made `FileDescriptor` `#[non_exhaustive]`
  and added `relative_path: Option<String>` field (use the builder pattern
  instead of struct literals).

- Add clipboard data locking methods ([#1064](https://github.com/Devolutions/IronRDP/issues/1064)) ([58c3df84bb](https://github.com/Devolutions/IronRDP/commit/58c3df84bb9cafc8669315834cead35a71483c34))

  Per MS-RDPECLIP sections 2.2.4.6 and 2.2.4.7, the local
  clipboard owner can lock shared clipboard data before requesting file
  contents, ensuring data stability during multi-request transfers.

- Add request_file_contents method ([#1065](https://github.com/Devolutions/IronRDP/issues/1065)) ([c30fc35a28](https://github.com/Devolutions/IronRDP/commit/c30fc35a28d6218603c1662e98e8b3053bea3aa5))

  Per MS-RDPECLIP section 2.2.5.3, this adds support
  for sending File Contents Request PDUs to retrieve remote file data
  during paste operations.

- Add SendFileContentsResponse message variant ([#1066](https://github.com/Devolutions/IronRDP/issues/1066)) ([25f81337aa](https://github.com/Devolutions/IronRDP/commit/25f81337aa494af9a21f55f12ec27fd946465cbe))

  Adds `SendFileContentsResponse` to `ClipboardMessage`, allowing
  clipboard backends to signal when file data is ready to be sent via
  `submit_file_contents()`.

- Always set FD_PROGRESSUI in FileDescriptor::encode ([#1299](https://github.com/Devolutions/IronRDP/issues/1299)) ([7e0bfd3c55](https://github.com/Devolutions/IronRDP/commit/7e0bfd3c550135a3c9c85cb66a478ce41c8641d9))

- Advertise Preferred DropEffect alongside FileGroupDescriptorW ([#1301](https://github.com/Devolutions/IronRDP/issues/1301)) ([5375bbb9dd](https://github.com/Devolutions/IronRDP/commit/5375bbb9ddb8b853973d050fa2efd0ed217ac17b))

  `initiate_file_copy` now advertises **both** `FileGroupDescriptorW` and
  `Preferred DropEffect` (`CFSTR_PREFERREDDROPEFFECT`) in the FormatList,
  and `handle_format_data_request` short-circuits a request for the latter
  with `DROPEFFECT_COPY` (0x00000001 LE).

- [**breaking**] Add CliprdrBackend::on_format_list_response(ok) hook ([#1300](https://github.com/Devolutions/IronRDP/issues/1300)) ([a4bc475360](https://github.com/Devolutions/IronRDP/commit/a4bc4753607d87ef0989d9df16a31cd22e7c7fde))

### <!-- 4 -->Bug Fixes

- Replace all from_bits_truncate with from_bits_retain ([#1144](https://github.com/Devolutions/IronRDP/issues/1144)) ([353e30ddfd](https://github.com/Devolutions/IronRDP/commit/353e30ddfdaafc897db10b8663e364ef7775a7fd))

  from_bits_truncate silently discards unknown bits, which breaks the
  encode/decode round-trip property. This matters for fuzzing because a
  PDU that decodes and re-encodes should produce identical bytes.
  from_bits_retain preserves all bits, including those not yet defined in
  our bitflags types, so the round-trip property holds.

### <!-- 7 -->Build

- Bump the patch group across 1 directory with 2 updates ([#1222](https://github.com/Devolutions/IronRDP/issues/1222)) ([3fe6d157e0](https://github.com/Devolutions/IronRDP/commit/3fe6d157e0b55bddfdac20af290a6cfa6e550576))


## [[0.5.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.4.0...ironrdp-cliprdr-v0.5.0)] - 2025-12-18

### <!-- 4 -->Bug Fixes

- Fixes the Cliprdr `SvcProcessor` impl to support handling a `TemporaryDirectory` Clipboard PDU ([#1031](https://github.com/Devolutions/IronRDP/issues/1031)) ([f2326ef046](https://github.com/Devolutions/IronRDP/commit/f2326ef046cc81fb0e8985f03382859085882e86)) 

- Allow servers to announce clipboard ownership ([#1053](https://github.com/Devolutions/IronRDP/issues/1053)) ([d587b0c4c1](https://github.com/Devolutions/IronRDP/commit/d587b0c4c114c49d30f52859f43b22f829456a01)) 

  Servers can now send Format List PDU via initiate_copy() regardless of
  internal state. The existing state machine was designed for clients
  where clipboard initialization must complete before announcing
  ownership.
  
  MS-RDPECLIP Section 2.2.3.1 specifies that Format List PDU is sent by
  either client or server when the local clipboard is updated. Servers
  should be able to announce clipboard changes immediately after channel
  negotiation.
  
  This change enables RDP servers to properly announce clipboard ownership
  by bypassing the Initialization/Ready state check when R::is_server() is
  true. Client behavior remains unchanged.

- [**breaking**] Removed the `PackedMetafile::data()` method in favor of making the `PackedMetafile::data` field public.

## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.3.0...ironrdp-cliprdr-v0.4.0)] - 2025-08-29

### <!-- 4 -->Bug Fixes

- [**breaking**] Remove the `on_format_list_received` callback (#935) ([5b948e2161](https://github.com/Devolutions/IronRDP/commit/5b948e2161b08b13d32bdbb480b26c8fa44d42f7)) 

## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.2.0...ironrdp-cliprdr-v0.3.0)] - 2025-05-27

### <!-- 1 -->Features

- [**breaking**] Add on_ready() callback (#729) ([4e581e0f47](https://github.com/Devolutions/IronRDP/commit/4e581e0f47593097c16f2dde43cd0ff0976fe73e)) 

  Give a hint to the backend when the channel is actually connected &
  ready to process messages.


## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.1.3...ironrdp-cliprdr-v0.2.0)] - 2025-03-12

### <!-- 7 -->Build

- Bump ironrdp-pdu

## [[0.1.3](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.1.2...ironrdp-cliprdr-v0.1.3)] - 2025-03-12

### <!-- 7 -->Build

- Update dependencies (#695) ([c21fa44fd6](https://github.com/Devolutions/IronRDP/commit/c21fa44fd6f3c6a6b74788ff68e83133c1314caa)) 


## [[0.1.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.1.1...ironrdp-cliprdr-v0.1.2)] - 2025-01-28

### <!-- 6 -->Documentation

- Use CDN URLs instead of the blob storage URLs for Devolutions logo (#631) ([dd249909a8](https://github.com/Devolutions/IronRDP/commit/dd249909a894004d4f728d30b3a4aa77a0f8193b)) 


## [[0.1.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-cliprdr-v0.1.0...ironrdp-cliprdr-v0.1.1)] - 2024-12-14

### Other

- Symlinks to license files in packages ([#604](https://github.com/Devolutions/IronRDP/pull/604)) ([6c2de344c2](https://github.com/Devolutions/IronRDP/commit/6c2de344c2dd93ce9621834e0497ed7c3bfaf91a)) 
