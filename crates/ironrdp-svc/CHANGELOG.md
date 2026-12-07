# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.10.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.10.0...ironrdp-svc-v0.10.1)] - 2026-12-07

### <!-- 1 -->Features

- Support Remote Credential Guard over RDPEAR ([#2256](https://github.com/Devolutions/IronRDP/issues/2256)) ([376eb8f566](https://github.com/Devolutions/IronRDP/commit/376eb8f56634e5c92d7137886e62ddeb6bbb280f)) 

  Remote Credential Guard redirects Kerberos and NTLMv2 operations over
  the `Microsoft::Windows::RDS::AuthRedirection` dynamic virtual channel
  (MS-RDPEAR) so TGT keys and password hashes remain client-owned instead
  of delegating credentials through CredSSP `TSTicketCreds`.
  
  Add `ironrdp-rdpear` with `no_std`/`alloc` outer envelope framing,
  strict ASN.1 DER `TSRemoteGuardInnerPacket` codecs, and portable NDR32
  type-serialization codecs for all 23 MS-RDPEAR Kerberos and NTLM
  request/response calls under both the published IDL profile and the
  Windows-native wire profile. Bound inbound static and dynamic channel
  reassembly before fragment retention via
  `SvcProcessor::max_message_size`, `DvcProcessor::max_message_size`, and
  `DrdynvcClient::with_max_transport_message_size`.
  
  Wire the opt-in `remote-guard` feature through `ironrdp-connector`, the
  async/blocking/Tokio drivers, `ironrdp-cfg`, `ironrdp-client`,
  `ironrdp-daemon`, and `ironrdp-agent` (`--remote-guard` and
  `ironrdp_remote_guard` with `Disabled`, `Negotiate`, `Ntlm`, and
  `Kerberos` modes) backed by `sspi` 0.23.1. RCG requires `HYBRID` or
  `HYBRID_EX` with `REDIRECTED_AUTHENTICATION_MODE_SUPPORTED`, strict TLS
  validation, and a completed CredSSP context handoff, and omits
  passwords, smart-card PINs, and auto-reconnect cookies from Client Info.

- Tag reassembly with recipient context ([#2271](https://github.com/Devolutions/IronRDP/issues/2271)) ([5a919df846](https://github.com/Devolutions/IronRDP/commit/5a919df846ff157584f8c30af9e5d1a58293b01f)) 

  Add `SvcProcessor::message_context` and
  `SvcProcessor::process_with_context` so static virtual channels with
  replaceable recipients can discard inbound data when no recipient is
  attached and drop partial fragment sequences when the recipient changes
  mid-message.
  
  `ChunkProcessor` continues counting received fragment bytes against both
  the declared message length and the configured maximum message size even
  after discarding buffered bytes, preserving framing validation across
  recipient changes.
  
  ---------

- Bound clients' channel message sizes ([#2430](https://github.com/Devolutions/IronRDP/issues/2430)) ([5baa5e1d0b](https://github.com/Devolutions/IronRDP/commit/5baa5e1d0bff162bdb52270b49ecb005c4530a21)) 

  None of the channels ironrdp-server attaches sets a message limit
  (`SvcProcessor::max_message_size`, `DvcProcessor::max_message_size`), so
  a client can make the server keep a message up to its declared 32-bit
  length, about 4 GiB, on each static channel and each dynamic channel.

- Add native microphone capture ([#2481](https://github.com/Devolutions/IronRDP/issues/2481)) ([8232d12c55](https://github.com/Devolutions/IronRDP/commit/8232d12c55fc2d2db5786ea22f7e746ca24c0575)) 

  Capture microphone audio through the RDPEAI dynamic channel and queue
  outgoing packets with ordered control replies.
  
  Expose polling and shutdown through the native audio session, and stop
  capture if the bounded uplink overflows.

- Warn on a static limit too small for DRDYNVC ([#2457](https://github.com/Devolutions/IronRDP/issues/2457)) ([fd8ebeb723](https://github.com/Devolutions/IronRDP/commit/fd8ebeb723d8fca38af8e24a1d0e42abe492c8f5)) 

  Without a dynamic channel limit, the static channel message limit also
  bounds the DRDYNVC static channel, so a limit under 1,600 bytes ends the
  session of a client that sends a full-size DRDYNVC data PDU
  (DYNVC_DATA_FIRST or DYNVC_DATA), as MS-RDPEDYC allows.
  `RdpServerBuilder::build` now logs a warning for that configuration, so
  it shows when the server is built rather than as a session that ends
  later.

### <!-- 4 -->Bug Fixes

- Bound compressed static channel reassembly by its declared length ([#2083](https://github.com/Devolutions/IronRDP/issues/2083)) ([134493ec3a](https://github.com/Devolutions/IronRDP/commit/134493ec3a745c186f2c98c65892b7a212c2bccd)) 

  ## Summary

- Decompress static channel chunks before reassembly ([#2602](https://github.com/Devolutions/IronRDP/issues/2602)) ([b327c18c7b](https://github.com/Devolutions/IronRDP/commit/b327c18c7bac00db8ab95397a067ff2608311e90)) 

  Static channels that negotiate CHANNEL_OPTION_COMPRESS_RDP can have
  their chunks compressed. ironrdp-svc reassembled those compressed bytes
  and passed them to the channel processor, which then failed to decode
  clipboard, drive, or DVC traffic.
  
  Decompress each compressed chunk before reassembly when a decompressor
  is available, using the compression package and history flags from the
  Channel PDU Header. Chunks carrying CHANNEL_PACKET_FLUSHED also reach
  the decompressor, even without CHANNEL_PACKET_COMPRESSED, so the
  receiver resets its history as the sender did. Keep the existing
  process() behavior for callers that do not provide one.



## [[0.10.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.9.0...ironrdp-svc-v0.10.0)] - 2026-10-27

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.11



## [[0.9.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.8.0...ironrdp-svc-v0.9.0)] - 2026-10-23

### <!-- 1 -->Features

- Add runtime-defined static channels: `StaticChannelSet::insert_dynamic` returns a `StaticChannelKey`, used by key- and name-based accessors such as `get_by_key`, `attach_channel_id_by_key`, `get_channel_id_by_channel_name` and `iter_by_key`, and the set gains `len` and `is_empty` ([#1517](https://github.com/Devolutions/IronRDP/issues/1517)) ([8b4c483ba0](https://github.com/Devolutions/IronRDP/commit/8b4c483ba0c900a8de0b2718347754f56dd363ba))

- `StaticChannelSet` holds at most `MAX_STATIC_CHANNELS` (31) channels, and `insert` no longer adds a new channel past that limit ([#1517](https://github.com/Devolutions/IronRDP/issues/1517)) ([8b4c483ba0](https://github.com/Devolutions/IronRDP/commit/8b4c483ba0c900a8de0b2718347754f56dd363ba))

- Add the provided `SvcProcessor::channel_options` method to set the channel options sent in the GCC Client Network Data, readable through `StaticVirtualChannel::channel_options` ([#1517](https://github.com/Devolutions/IronRDP/issues/1517)) ([8b4c483ba0](https://github.com/Devolutions/IronRDP/commit/8b4c483ba0c900a8de0b2718347754f56dd363ba)) ([#2177](https://github.com/Devolutions/IronRDP/issues/2177)) ([8575afc308](https://github.com/Devolutions/IronRDP/commit/8575afc308ba7f67fced0b0f61ce07fa4aca5995))

- Add `StaticChannelSet::set_maximum_chunk_size` and `client_encode_svc_messages_with_max_chunk_len` to send static channel data in chunks of the negotiated `VCChunkSize`, up to `MAX_CHANNEL_CHUNK_LENGTH` ([#1622](https://github.com/Devolutions/IronRDP/issues/1622)) ([4e3903fbbe](https://github.com/Devolutions/IronRDP/commit/4e3903fbbef2904505f35e3437a7106807ac5987))

### <!-- 4 -->Bug Fixes

- Reject malformed static channel fragment sequences, such as a fragment without an initial fragment or data that does not match the declared length ([#1517](https://github.com/Devolutions/IronRDP/issues/1517)) ([8b4c483ba0](https://github.com/Devolutions/IronRDP/commit/8b4c483ba0c900a8de0b2718347754f56dd363ba))

### <!-- 7 -->Build

- Bump the minimum supported Rust version to 1.94 ([#1495](https://github.com/Devolutions/IronRDP/issues/1495)) ([0aeea76e95](https://github.com/Devolutions/IronRDP/commit/0aeea76e95e6b6b590d65be353dd00596d50a895))

- [**breaking**] Update `ironrdp-core` public dependency to 0.3

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.10



## [[0.8.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.7.0...ironrdp-svc-v0.8.0)] - 2026-07-10

### <!-- 7 -->Build

- [**breaking**] Update `ironrdp-pdu` public dependency to 0.9



## [[0.7.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.6.0...ironrdp-svc-v0.7.0)] - 2026-05-27

### <!-- 1 -->Features

- Add SvcMessage::encode_unframed_pdu for headerless encoding ([#1093](https://github.com/Devolutions/IronRDP/issues/1093)) ([a21378e16a](https://github.com/Devolutions/IronRDP/commit/a21378e16a3a5af36428ba9a226b08acc5113eb6)) 

### <!-- 7 -->Build

- Bump the patch group across 1 directory with 2 updates ([#1222](https://github.com/Devolutions/IronRDP/issues/1222)) ([3fe6d157e0](https://github.com/Devolutions/IronRDP/commit/3fe6d157e0b55bddfdac20af290a6cfa6e550576)) 


## [[0.4.1](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.4.0...ironrdp-svc-v0.4.1)] - 2025-06-27

### <!-- 1 -->Features

- Implement `fmt::Debug` of `SvcMessage` (#791) ([5482365655](https://github.com/Devolutions/IronRDP/commit/5482365655e5c171cd967eda401b01161a9f6602)) 

## [[0.4.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.3.0...ironrdp-svc-v0.4.0)] - 2025-05-27

### <!-- 7 -->Build

- Bump bitflags from 2.9.0 to 2.9.1 in the patch group across 1 directory (#792) ([87ed315bc2](https://github.com/Devolutions/IronRDP/commit/87ed315bc28fdd2dcfea89b052fa620a7e346e5a)) 


## [[0.3.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.2.0...ironrdp-svc-v0.3.0)] - 2025-03-12

### <!-- 7 -->Build

- Bump ironrdp-pdu


## [[0.2.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.1.3...ironrdp-svc-v0.2.0)] - 2025-03-12

### <!-- 7 -->Build

- Update dependencies (#695) ([c21fa44fd6](https://github.com/Devolutions/IronRDP/commit/c21fa44fd6f3c6a6b74788ff68e83133c1314caa)) 

## [[0.1.3](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.1.2...ironrdp-svc-v0.1.3)] - 2025-01-28

### <!-- 6 -->Documentation

- Use CDN URLs instead of the blob storage URLs for Devolutions logo (#631) ([dd249909a8](https://github.com/Devolutions/IronRDP/commit/dd249909a894004d4f728d30b3a4aa77a0f8193b)) 


## [[0.1.2](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.1.1...ironrdp-svc-v0.1.2)] - 2024-12-14

### Other

- Symlinks to license files in packages ([#604](https://github.com/Devolutions/IronRDP/pull/604)) ([6c2de344c2](https://github.com/Devolutions/IronRDP/commit/6c2de344c2dd93ce9621834e0497ed7c3bfaf91a)) 
