# Nano transport stack wire format

No Microsoft Open Specification documents the Nano transport stack (`rdpnanoTransport.dll`, the "Basix" DCT library).
This note describes what IronRDP implements, following the Windows App 2.0.1747.0 client, so the `oracle: reference` markers in its tests have one place to point to.
Fields whose meaning was not recovered are named after their offset and kept raw.

## Sources

Every section was written from a disassembly and decompilation of these files, read in IDA; addresses quoted in a section belong to the file it names:

| File | Version | Sections |
| --- | --- | --- |
| `rdclientax.dll`, `msrdc.exe` | Windows App 2.0.1747.0 | Orchestration, side transport signaling, connection control, rendezvous link and service, ICE session description, containment switches |
| `rdpnanoTransport.dll` | 3.2503.11002.47a90a1 | The stack's own layers: RTP framing through the FEC symbol header, the TCP/UDP bridge, the SMILES V3 header and the side transport stack |
| Host files | See [Host side](#host-side) | Host side |

No traffic between a Microsoft client and a Microsoft host was captured, and no IronRDP peer was run against either.
An `oracle: reference` marker citing a section therefore pins this reading of the binaries, not observed bytes.

## Where the stack is used

The client (`rdclientax.dll`) loads `rdpnanoTransport.dll` for three things:

- RDP-UDP version 3: when the SYN negotiates `RDPUDP_PROTOCOL_VERSION_3`, the client wraps the UDP stream with the stack's URCP rate controller and falls back to version 2 when that fails.
  That is MS-RDPEUDP2, which `ironrdp-rdpeudp` already implements.
- `ConnectUsingRdpNanoStack`: a WebSocket gateway connection with the usual RD Gateway headers, which IronRDP already implements over `tokio-tungstenite`.
- The Nano transport stack proper (`CreateRdpNanoTransportConnector`), selected by the AVD orchestration: the whole session runs over multiplexed channels of the stack, and DVC plugins attach to its channels.
  This note covers that stack.
- The AVD side transport (`CreateRdpNanoClientSideTransport`, used by the `TsSideTransport` plugin): SMILES links negotiated over `CONCTRL` that carry an MS-RDPEMT tunnel beside the gateway connection, or the whole connection when it starts directly on them.
  Its stack is described under [Side transport stack](#side-transport-stack) and its use under [What the side transport carries](#what-the-side-transport-carries).

All Basix payload fields are little-endian; the RTP header is big-endian as RFC 3550 requires.

## Layers

The client builds its channel stacks from named descriptions.
From the bottom:

| Layer | Payload type | Role |
| --- | --- | --- |
| ICE filter | none | Candidate gathering and connectivity checks (STUN, TURN), standard ICE |
| RTP filter or SRTP filter | none | RTP framing; SRTP when the stack description asks for it |
| Connection prober (`MTUProbe`) | 102 | Handshake and path MTU probing |
| Keepalive filter | 101 | Liveness and MTU tracking |
| Connection handshake filter | 96 | Connection ID agreement |
| Rate controller (URCP or fixed) | 100, 104 | Congestion control, acknowledgements, FEC |
| Multiplexer (`MuxDCT`) with optional sequencer | 97, 35 | Channels, ordering |

IronRDP implements the RTP framing, the handshake, the keepalive, the multiplexer, the sequencer header with reordering by dependency, and the FIN handshake in `NanoConnection`.
It decodes the rate controller handshake, and with the `srtp` feature `NanoConnection` can run over the SRTP filter when the caller supplies its keys.

Two stacks were found in the client besides this table:

- `UpdTcpChannelBridge::OnTcpOpened` builds the UDP side of a TCP-bridged connection as `udp(shared)`, `MTUProbe`, then `tls` (DTLS through Schannel, pinned to the TCP connection's server certificate) when `Bridge.EnableDTLSOverUDP` is set, then `KeepAlive`, then the URCP rate controller; it logs "Configuration error: DTLS for UDP requested, but TCP connection had no server key!" when the pin is missing.
  IronRDP implements this stack, described under [TCP/UDP bridge](#tcpudp-bridge).
- `RawUdpRdpTransportFilter` (`rdnanolib`) frames packets without RTP for the AVD side transport; it is described under [Raw UDP filter](#raw-udp-filter).

## RTP framing

Every datagram is an RTP packet (RFC 3550 §5.1): version 2, padding to a multiple of 4 when the sender asks for it, an optional header extension, marker bit, 7-bit payload type, 16-bit sequence number, 32-bit timestamp and 32-bit SSRC.
The RTP filter writes the connection ID into the high 16 bits of the SSRC; the multiplexer writes the channel ID into the low 16 bits.
A datagram whose first byte has version 2 and whose second byte is between 193 and 223 is RTCP.

| Payload type | Consumer |
| --- | --- |
| 35 | Multiplexed channel data |
| 96 | Connection handshake filter |
| 97 | Multiplexer control |
| 100 | Rate controller initializer (SYN, SYN-ACK) |
| 101 | Keepalive filter |
| 102 | Connection prober |
| 104 | Rate controller feedback, consumed below the multiplexer |

Each outgoing packet also carries a delivery mode: 1 best effort, 2 guaranteed, 3 guaranteed fence.
Handshake packets use fence, control packets guaranteed, keepalives best effort.

## Connection handshake

Payload type 96, 3 bytes.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `type`: 0 request, 1 response; any other value is rejected |
| 1 | 2 | `connectionId` |

The initiator picks a random connection ID between 1 and 65535 and sends a request; the peer answers with a response carrying the same ID.

## Keepalive

Payload type 101.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `maxReceivedSize`: the largest payload the sender received from the peer, which the peer uses as MTU feedback |
| 4 | 4 | `flags` |
| 8 | 8 | `intervalMs`, only with flag `0x1`: the sender's keepalive interval |
| 16 | 8 | `disconnectTimeoutMs`, only with flag `0x1`: one of two configured durations, chosen by whether the connection is still in its grace period |
| 24 | 4 | `mtuFrequency`, only with flags `0x1` and `0x8` |
| 28 | 4 | `mtuProbeFrequency`, only with flags `0x1` and `0x8` |
| 32 | 8 | `mtuTimeoutMs`, only with flags `0x1` and `0x8` |

| Flag | Meaning |
| --- | --- |
| `0x1` | Configuration present; the receiver resets its timer and answers with `0x2`, or `0x2 \| 0x10` when `0x8` was set |
| `0x2` | Acknowledgement; re-arms the timer, and with `0x10` enables small keepalives |
| `0x4` | Close ("UDP Transport closed due to peer notification") |
| `0x8` | MTU block present |
| `0x10` | Small-keepalive acknowledgement |

The minimum size is therefore 8, 24 or 40 bytes.
A keepalive may be padded to a larger size to probe the path MTU; the padding is not zeroed.
Without the handshake mode the flags are not interpreted, and a `maxReceivedSize` of `0xFFFFFFFF` means close.
The receiver logs a gap longer than 1.5 intervals and closes the transport ("UDP Transport closed due to KeepAlive Timeout") once the disconnect timeout passes.

## Connection prober

Payload type 102.
Every packet starts with a 16-bit `type`.

| Type | Name | Body |
| --- | --- | --- |
| 1 | SYN | `last` u8 (non-zero on the last probe of a series), then padding up to the probe size, not zeroed |
| 2 | SYN-ACK | `mtu` u16: the largest probe the peer received, type included |

The receiver of a SYN computes its size as the body length plus 2.
The exchange and its timers are described under [TCP/UDP bridge](#prober).

## Rate controller initializer

Payload type 100.
Every packet starts with a 16-bit `type`; a value greater than 2 is rejected ("invalid flags field").

| Type | Name | Body |
| --- | --- | --- |
| 0 | SYN | `protocolVersion` u16, `receiverLogWindowSize` u8, `initialSN` u64, `urcpType` u16, `retryIndex` u16 (15 bytes, `SynData::Encode`) |
| 1 | SYN-ACK | `elapsedMs` u32, `retryIndex` u16 (6 bytes, `SynAck::Encode`) |
| 2 | SYN-ACK-OF-ACK | not recovered |

A peer rejects a SYN whose `protocolVersion` differs from its own.
`elapsedMs` is the time in milliseconds between a timestamp the sender recorded and the SYN-ACK; `retryIndex` echoes the SYN being answered.
Receiving a data packet also completes the exchange, and `RateController.SkipInitialHandshake` (false by default) skips it.
The side transport sets it (see [Rate controller host](#rate-controller-host)), so payload type 100 never travels there.
The values the client puts in `protocolVersion` and `urcpType` were not recovered, so IronRDP's bridge runs without this exchange, as with `SkipInitialHandshake`, and both sides start from fixed initial sequence numbers.
Payload type 104 packets shorter than 1000 bytes are logged as `URCPDummyPacket`.

## FIN packets

Payload type 106, 42 bytes, sent by the stream wrapper (`SendAFinStatePacket`) and checked by `RawUdpRdpTransportFilter`:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `version`, 1 |
| 1 | 8 | `magicWord` |
| 9 | 1 | `finFlag`: 1 FIN, 2 FIN-ACK, 3 ACK-FIN-ACK |
| 10 | 32 | `securityCookieHash` |

A packet shorter than 42 bytes or with another magic word is dropped.
On a FIN only, the receiver compares the hash with its `RawUdpRdpFilter.SecurityCookieHash` property and ignores a mismatch; the sender writes zeros.
A FIN is answered with a FIN-ACK and sets the closing reason to peer-triggered; a FIN-ACK is answered with an ACK-FIN-ACK; an ACK-FIN-ACK closes the stream.
The raw UDP filter's constructor (`0x1801372C4`) stores the magic word `0x5577668844994321` and version 1; the receiver compares it as a native (little-endian) 64-bit value, so it travels as `21 43 99 44 88 66 77 55`, and IronRDP exposes it as `raw_udp::FIN_MAGIC_WORD`.
On close, the filter (`InternalClose`, `0x180138C60`) sends a FIN up to 4 times, waiting 600 ms for an answer after each.
The session host's adapter has no payload type 106 and uses payload type 104 for its close steps instead (see [Host stack over ICE](#host-stack-over-ice)).
Whether the RTP-framed stack sends FIN packets was not recovered, so `ConnectionConfig::fin_magic_word` stays the caller's; without it IronRDP closes without the handshake.

## Stream integrity header

With `EnableSequencerHeader`, the stream wrapper's `SequencerReader` checks a header in front of each packet it receives from the rate controller:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `codedLength` |
| 2 | 2 | `checksum` |
| 4 | 1 | `extensionLength` |
| 5 | `extensionLength` | skipped |

The packet that follows starts with a 16-bit sequence number; `checksum` is the RFC 1071 ones' complement checksum (`compute16bitOnesComplementChecksum`, big-endian words) of the `codedLength` bytes after it.
Extra bytes are trimmed; a shorter packet or a mismatch is logged (`HeaderCheckFailed`), with mismatches recorded per sequence number.
What the client does with a packet that fails the check was not recovered.

The writer is `0x1801D9EE8`, called by the `SequencerWriter` of the rate controller host (`0x1801DE670`).
It measures the data, computes `compute16bitOnesComplementChecksum` (`0x1802D27D0`) over it, then reserves 7 bytes in front and writes `codedLength` (the data length), `checksum` and an `extensionLength` of 0, each with native little-endian stores (`0x1801201A4` copies a 16-bit value with `mov [rcx], ax`), followed by the 16-bit sequence number.
Without the header it reserves only the 2 bytes of the sequence number.
The checksum adds big-endian 16-bit words with an odd trailing byte in the high half, as RFC 1071 does.
See [Rate controller host](#rate-controller-host) for when the header is present.

## Channel multiplexer

Payload type 97, delivery mode guaranteed, channel ID in the low 16 bits of the SSRC.
Every control packet starts with a 32-bit `type`.

| Type | Name | Body |
| --- | --- | --- |
| 2 | Channel create | `nameLength` u16 (at most 256), `name`, `value` u32, `dataLength` u32, `data`, `counter` u64 |
| 3 | Channel open | `dataLength` u32, `data`, `counter` u64 |
| 4 | Channel close | `reason` u32, always 0 |

The client creates channels; a client that receives a create request rejects it ("Channel create request not valid for endpoint").
The receiver of an open request reads `dataLength` and `data` only when at least 4 bytes follow the type, and does not require `counter`.
A second open request for an open channel is logged and ignored.
The meaning of `value`, `data` and `counter` was not recovered; IronRDP sends 0 and empty data.

Channel data uses payload type 35 with the channel ID in the SSRC.

## Sequencer header

When the orchestration enables `EnableSequencerHeader`, the sender numbers each channel data packet with a 48-bit sequence number, starting at 0, whose low 16 bits become the RTP sequence number, and prepends 8 bytes:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `flags`, less than 7 |
| 1 | 1 | reserved, 0 |
| 2 | 2 | `dependency` bits 0 to 15 |
| 4 | 4 | `dependency` bits 16 to 47 |

The flags and dependency depend on the delivery mode:

| Mode | Flags without dependency | Flags with dependency | Dependency | Updates |
| --- | --- | --- | --- | --- |
| Best effort | 0 | 1 | last fence | none |
| Guaranteed | 2 | 3 | last guaranteed packet | last guaranteed |
| Guaranteed fence | 4 | 5 | last guaranteed packet | last guaranteed, last fence |

A packet has a dependency once a packet it can depend on was sent.
Whether control packets also carry the header was not determined; IronRDP adds it to channel data only.
IronRDP's receiver extends the RTP sequence number to 48 bits, holds a packet until its dependency was delivered, then releases the packets waiting for it, and drops duplicates; the Windows App reader of this header was not recovered, so the buffer bounds are IronRDP's.

## SRTP

The well-known stack 13 is `ICEFilter`, `SrtpFilter`, `MTUProbe`, `KeepAlive` (stack 12 is the same with `RtpFilter`).
The SRTP filter reads `SRTP.MasterKeys`, or `SRTP.IncomingMasterKeys` and `SRTP.OutgoingMasterKeys`, from its stack description and throws "Tried to create SrtpFilter without master keys" without them.
No code in `rdpnanoTransport.dll` or `rdclientax.dll` writes these properties: the filter's constructor is the only reference to the strings, and `rdclientax.dll` has no SRTP string, so the keys must come from an embedder of the library and their source in a Windows App session is unknown.
The library can export TLS keying material (`SECPKG_ATTR_KEYING_MATERIAL_INFO` then `SECPKG_ATTR_KEYING_MATERIAL` through Schannel, with a caller-supplied label and context), but no caller passes the result to the SRTP filter either.

`SrtpContext` follows RFC 3711:

- Session keys come from the AES-CM key derivation with labels 0, 1 and 2 and a key derivation rate of 0.
- `KeystreamMode` is `CounterMode` (the default) or `GaloisGounterMode` (sic); F8 is rejected, and so is SRTP without encryption, or without authentication outside GCM (`0x1802A163C` in 3.2611).
- The counter mode IV is the 14-byte salt, XOR the big-endian SSRC at byte 4, XOR the big-endian packet index at byte 6 as a 64-bit value, with the last two bytes 0.
- The GCM IV is the 12-byte salt, XOR the SSRC at byte 2, XOR the packet index at byte 4 (RFC 7714).
- `AuthenticationMode` is `HMACSha1`; GCM warns that RFC 7714 recommends no authentication tag.
- Per-packet overhead is the tag length, plus 16 in GCM mode, plus 2 when a flag the filter always sets is on.

These are the IV constructions of RFC 3711 and RFC 7714, so the `srtp` feature re-exports `ironrdp-srtp` rather than implementing them again, and builds the filter's packet layout below on its packet transform (`SrtpPacketCipher`).

### SRTP packet layout

The addresses in this section are in the `rdpnanoTransport.dll` 3.2611.21002.b7d4989 of Windows App 2.0.1750.0, the next release, whose SRTP code was read because no 3.2503 database had it open; the strings this note quotes from 3.2503 are the same.

- The filter's constructor (`0x180175968`) builds one `SrtpContext` for each direction from the master keys, the keystream mode and the authentication mode, and sets each context's resequencing flag (`+32`) unconditionally, which is the flag of the overhead above.
- The keystream mode values are `Null` 0, `CounterMode` 1, `F8` 2 and `GaloisGounterMode` 3, and the authentication modes are `None` 0 and `HMACSha1` 1 (the enum translators at `0x1802A1C90` and `0x1802A1D0C`).
  In this build the filter passes `GaloisGounterMode` to the reader of the keystream mode property, and `HMACSha1` to the reader of the authentication mode unless the keystream mode is `GaloisGounterMode`, where it passes `None`; that these are the values of absent properties is inferred from the reader's signature.
- `CreateCryptoObjects` (`0x1802A1E50`) sets the tag length to 10 bytes with `HMACSha1` and to 0 without authentication, so counter mode carries the 80-bit tag of `AES128_CM_HMAC_SHA1_80` and GCM only its 16-byte AEAD tag (`GetPacketOverheadBytes`, `0x1802A3574`).
- When the stack description has `ServerConnectionId`, the filter writes it into the connection ID, the high 16 bits of the SSRC, of every packet it sends (`InternalQueueWrite`, `0x1801768C0`).

Sending a packet (`0x1802A49F0`) with the resequencing flag:

1. The packet index is a 48-bit counter of the context, incremented for every packet sent, not the RTP sequence number.
2. The filter appends the packet's original RTP sequence number as 2 little-endian bytes after the payload (`0x1801201A4`), then writes the low 16 bits of the index into the header's sequence number field.
3. It encrypts from byte 12 to the end of the packet, so the 2 trailing bytes are encrypted with the payload; the SSRC of the IV is the connection ID in the high 16 bits and the channel ID in the low 16 bits.
   The encrypted part starts at byte 12 whatever the header carries, so CSRCs or a header extension would be encrypted too.
4. With `HMACSha1` it hashes the packet, then a big-endian roll-over counter, and appends the first 10 bytes of the HMAC-SHA1, as RFC 3711 authenticates its roll-over counter; the counter itself is not sent, which `GetPacketOverheadBytes` confirms by counting no bytes for it.
   The roll-over counter is the index shifted right by 16, minus 1 when the low 16 bits of the index are 0, which differs from RFC 3711 for those packets.
   The `SrtpContext` constructor (`0x1802A163C`) starts the send counter at 0, so the first packet authenticates the counter `0xFFFFFFFF`.

Receiving a packet (`0x1802A3768`, checks in `0x1802A429C`):

1. A datagram of RTP version 2 whose second byte is between 193 and 223 is treated as SRTCP, anything else as SRTP; a packet shorter than 12 bytes or than its tag is dropped ("Packet too short, dropping.", "Packet too short to contain authentication tag.").
2. The index comes from the header's sequence number with the 16-bit roll-over estimate of RFC 3711, which moves the estimate's reference before the tag is checked, and a 64-packet replay window drops repeats ("Duplicate packet detected!").
   The window starts empty with a highest index of 0, so the packet of index 0 is accepted once.
3. The tag is checked with the same roll-over counter rule ("Packet signature mismatch!"), then the packet is decrypted from byte 12 with the SSRC the header carries.
4. With the resequencing flag, the last 2 bytes of the decrypted payload replace the header's sequence number, and the payload is passed up without them.

So the protected packet is the RTP header carrying the sender's packet counter, the encrypted payload followed by the encrypted little-endian original sequence number, then the tag.
The layers above see the original sequence numbers, which may repeat or jump, while SRTP sees a dense counter, so its replay window and roll-over estimate work whatever the layers above number.

Receiving SRTCP (`0x1802A3A74`) follows RFC 3711 and RFC 7714 with the receive context's SRTCP session keys, which the `SrtpContext` constructor derives with labels 3, 4 and 5 (`DeriveSessionKeysRTCP`) after the SRTP ones:

1. In counter mode the datagram is the RTCP packet, the big-endian `E` flag and 31-bit SRTCP index, then the 10-byte tag, the HMAC-SHA1 of everything before it (RFC 3711 section 3.4); a datagram shorter than the tag and index is dropped.
   Without authentication, which is GCM, it is the packet with its 16-byte AEAD tag, then the `E` flag and index, and the additional data is the first 8 bytes followed by the `E` flag and index (RFC 7714 section 9); a datagram shorter than 12 bytes is dropped.
2. The sender SSRC is bytes 4 to 7, and the IVs are those of SRTP with the SRTCP index in place of the packet index.
3. A 64-packet replay window of its own (`+0x48` and `+0x50`, where SRTP's is at `+0x38` and `+0x40`), shared by every sender SSRC and starting empty at index 0, is checked before the tag and moved after it ("Duplicate packet detected!").
4. With the `E` flag clear nothing is decrypted, and in GCM nothing is authenticated either, so the packet passes up with its AEAD tag still attached; GCM also skips decryption and the tag when no more than the 8-byte header comes before the trailer.
5. The 8-byte header becomes an RTCP descriptor (`IODescriptor::DeserializeRTCP`) and the rest is passed up.

Sending has no SRTCP path.
`0x1802A49F0` serializes every descriptor through `IODescriptor::Serialize` (`0x1801C9068`), which writes an RTCP header for a payload type of 128 or more, then resequences and protects the result as SRTP with the SRTP keys; a receiving filter takes a packet type between 193 and 223 as SRTCP under the SRTCP keys, so such a packet would not come through.
No instruction in the library stores a byte constant of 128 or more outside JSON, WebSocket and C runtime code, and `RtcpHeader::Encode` is reached only from `Serialize`, so nothing found makes Nano send RTCP through the filter.

`DCTFactory::GetWellKnownStackDescription` (`0x1801E4844`) also builds a stack of `ICEFilter`, a TLS filter with `Tls.UseSRTP` set to true, and further layers, but `Tls.UseSRTP` has no other reference in the library, so nothing derives the master keys from the DTLS handshake; the keys still come only from the stack description.

IronRDP implements this layout in `srtp_filter` for `AES128_CM_HMAC_SHA1_80` (counter mode with `HMACSha1` and a 16-byte key), and `AEAD_AES_128_GCM` and `AEAD_AES_256_GCM` (GCM without `HMACSha1`), and `NanoConnection::with_srtp` runs a connection over it.
It differs from the client in these points:

- The null and f8 keystreams and counter mode without authentication have no profile, as the client refuses them too; GCM with an HMAC-SHA1 tag after the AEAD tag, and counter mode with another key length, which the client accepts, have none either.
- The receiver moves its highest index and window only for a packet that authenticates, as RFC 3711 requires.
- The sender stops once its 48-bit counter is used up, where the client's counter wraps and repeats keystream.
- The sender refuses RTCP rather than protecting it as SRTP.
- `SrtpFilterReceiver::unprotect_rtcp` keeps one SRTCP replay window per sender SSRC, and refuses GCM SRTCP whose tag it cannot check: without the `E` flag, or with no room for the tag.
- `NanoConnection` still drops RTCP before the filter, protected or not and without checking its tag, since no layer of it reads RTCP, and it does not give out its receiver.
  Reading SRTCP next to a protected connection takes a `SrtpFilterReceiver` of its own, built from the same master keys, whose SRTCP replay windows are its own.

The caller supplies the master keys and salts, the modes and the connection ID; no Windows App session was seen supplying them, so the filter was never run against a session host.
`ironrdp-rdpnano-tokio` takes the filter in `NanoUdpTransport::connect_with_srtp` and `accept_with_srtp` (its `srtp` feature), and the IronRDP client has no setting for it, since the source of the keys is unknown.
The bridge and the side transport have no SRTP layer in the client, so their drivers take no filter.

## Connection state machine

`NanoConnection` implements this subset:

1. The client sends a handshake request every retry interval until a response with its connection ID arrives or the handshake times out.
2. The server adopts the client's connection ID, answers, and answers again any retransmitted request.
3. Once connected, packets carrying another connection ID are rejected and each side sends a keepalive every interval; the connection closes when nothing arrives for the idle timeout.
4. The client creates channels; the server reports each request and opens it when the caller accepts it; either side closes a channel.

## URCP header

The default rate controller (`RateController.Type` absent or 1, 2, 5, 6 or 7) is URCP, `CUDPRateController`.
It sends payload type 35, reliable and unreliable data and acknowledgement-only packets alike, each starting with this header (encoder `sub_1802ABF94`, decoder `sub_1802AB950`):

| Present with | Field | Size | Content |
| --- | --- | --- | --- |
| always | `flags \| logWindowSize << 12` | 2 | Low 12 bits flags; the client writes a log window size of 13, the server 12 |
| `0x001` ACK | `ackSN` | 2 | Low 16 bits of the highest sequence number received in order |
| | `receivedTs` | 3 | u16 low bits then u8 high bits: receive time of `ackSN` in 4 µs units |
| | `sendAckTimeGap` | 1 | Milliseconds between that receive and this acknowledgement, saturating at 255 |
| | `numDelayedAcks \| timeScale << 4` | 1 | Count (at most 15) of the delay deltas that follow, and their scale |
| | delay deltas | `numDelayedAcks` | Receive time differences of the packets before `ackSN`, in µs shifted right by `timeScale` |
| `0x040` OVERHEADSIZE | `overheadSize` | 1 | Per-packet overhead of the sender's lower layers |
| `0x400` FEC-ACK | see [FEC acknowledgement](#fec-acknowledgement) | | |
| `0x100` DELAYACKINFO | `maxDelayedAcks`, `delayedAckTimeoutMs` | 1, 2 | The sender's delayed acknowledgement settings; the client sends a timeout of 20 |
| `0x010` AOA | `ackOfAcksSN` | 2 | Lowest sequence number the sender still tracks |
| `0x004` DATA | `dataSN` | 2 | Sequence number of the payload that follows the header |
| `0x008` ACKVEC | see [Acknowledgement vector](#acknowledgement-vector) | | |

The flags are written in table order and the payload follows the last field.
ACK and ACKVEC are mutually exclusive ("FlagAck and FlagAckVector can't be set simultaneousy"); the largest header is 78 bytes.
Every 16-bit sequence number is extended against the receiver's 64-bit state.
This is the MS-RDPEUDP2 header with flag `0x400` added, except that the acknowledgement packs `numDelayedAcks` in the low nibble of its fourth byte.

### Acknowledgement vector

The vector (`AckVector::Decode`) is the MS-RDPEUDP2 one: `baseSN` u16, then a byte with the number of coded bytes in bits 0 to 6 and, in bit 7, whether `receivedTs` (3 bytes) and `sendAckTimeGap` (1 byte) follow, then the coded bytes.
A coded byte with bit 7 clear is a bitmap of 7 sequence numbers, lowest first; with bit 7 set, bit 6 is the state and bits 0 to 5 a run length.
The client uses runs for more than 7 equal states and writes at most 21 coded bytes.

### FEC acknowledgement

| Present with | Field | Size | Content |
| --- | --- | --- | --- |
| always | `fecFlags` | 1 | Bits 0 to 3 gap count; `0x10` ack-of-FEC-ack present; `0x20` FEC ack present; `0x80` gap list truncated |
| `0x20` | `ackIndex` | 2 | Index of this FEC acknowledgement, bumped when its content changes |
| | `frameId` | 2 | Highest frame received |
| | `recvPct` | 1 | `100 × (source + repair symbols received) / K` for that frame, saturating at 255 |
| | `srcEsiPct` | 1 | `100 × highest source ESI received / K`, saturating at 255 |
| | gaps | 2 each | `frameOffset` u8, then `pct \| round << 6`: the missing share of an undecoded frame in units of 1/64 and the repair round |
| `0x10` | `ackedFecAckIndex` | 2 | The FEC acknowledgement index the sender received |

The receiver lists at most 15 undecoded frames within 255 of the top one and resends its acknowledgement every 100 ms until the sender acknowledges the index.
The sender answers a gap with `ceil(pct × K / 64)` repair symbols of the next round.

## URCP reliability

IronRDP's `RateController` follows the client's rules (`CUDPRateController` and its outbound and inbound halves):

- The first sequence number is 2 (`InitialSendSN`); every data packet, a retransmission included, takes the next one.
- The receiver sends an ACK when packets are in order, an ACKVEC from the first missing packet to the highest received when there is a gap, and delays an in-order acknowledgement while no more than `maxDelayedAcks + 1` packets wait, for at most `max(10, delayedAckTimeout − age)` ms.
- The sender's ack-of-acks moves the receiver's lower bound past packets the sender no longer tracks.
- Loss: when an ACKVEC reports more than 6 packets after an unacknowledged one (mode 1, threshold 6, from the default byte 22), the packet is armed for 5 ms and declared lost if the condition still holds then.
- Timeout: a packet expires `max(last 5 RTT samples) × (n + 2)` ms after it was sent, or `500 × (n + 1)` ms before any sample, where `n` counts its retransmissions; the retransmission timeout is `clamp(max(min(x, 3 × smoothedDelay), MinimumRTO), 10, 2000)` with `MinimumRTO` 0 and a smoothed delay that starts at 500 ms, follows `0.9 × old + 0.1 × sample` and is capped at 1000 ms.
- After 50 retransmissions the transport closes ("RELIABILITY_RetryLimitExceeded").
- Only reliable packets are retransmitted; unreliable ones (FEC symbols among them) are acknowledged but not resent.
- A sender keeps fewer than `2^min(local, peer logWindowSize) − 2` packets in flight.
- `DELAYACKINFO` goes on every 16th packet and `OVERHEADSIZE` on every 64th acknowledgement.

The default congestion controller, `CUdpURCPV2`, is a token bucket whose rate starts at 64000 bytes per second, with a 32000 bytes-per-second floor, driven by a one-way delay estimator and a TFRC-like loss model.
Its update rules were only partly recovered, so IronRDP paces with an optional fixed rate (`RateControllerConfig::pacing_rate`) instead.

## FEC symbol header

An FEC symbol is the payload of an unreliable URCP data packet (built by `sub_1802C718C`, read by `sub_1802CBBA4`):

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `lastSymbolSize`: frame size minus `1232 × (K − 1)`, between 1 and 1232 |
| 2 | 2 | `frameId` |
| 4 | 2 | `K`: number of source symbols, non-zero |
| 6 | 2 | `symbolId`: `ESI & 0x7FF` for a source symbol; `0x8000 \| (round & 0xF) << 11 \| (index & 0x7FF)` for a repair symbol, whose RFC 6330 ESI is `K + index` |
| 8 | 1232 | Symbol |

The sender concatenates a burst of packets into a frame and encodes it as one RaptorQ (RFC 6330) source block with symbol size 1232: the binary carries the RFC 6330 V0 and systematic index tables, and the 8-byte header replaces RFC 6330's FEC payload ID.
IronRDP decodes and encodes the header; it does not implement the RaptorQ code, and how a decoded frame is split back into packets was not recovered.

## TCP/UDP bridge

`UpdTcpChannelBridge` pairs a TCP connection with a UDP flow and sends each packet over UDP when the flow is open and the packet's size and delivery mode fit, else over TCP.
The TCP side (well-known stack 8, 9 for the server) is TCP, TLS when `Bridge.EnableTLSOverTCP` (true by default), then the [connection handshake](#connection-handshake), which agrees the connection ID.
`OnTcpOpened` copies the connection IDs, the role, `Tcp.ConnectAddr`, the `RateController.*`, `Bridge.EnableDTLSOverUDP` and `Tls.*` settings into the UDP stack, which is, from the wire up:

| Layer | Payload type | Content |
| --- | --- | --- |
| RTP | | 12-byte header; sequence number and timestamp 0, never checked on receive |
| Shared port | | Connection ID in the high 16 bits of the SSRC; drops datagrams for unknown IDs |
| Prober (`MTUProbe`) | 102 | [Prober](#prober) |
| DTLS, when `Bridge.EnableDTLSOverUDP` | 99 for handshake records, else the payload type of the record's content | [DTLS](#dtls) |
| Keepalive | 101 | [Keepalive](#keepalive-1) |
| URCP | 35 | [URCP header](#urcp-header) |

No multiplexer sits above URCP: the bridge carries one stream.
The UDP destination is `Udp.SendAddr`, or with the default `@automatic` the source of the first datagram received; it does not come from the TCP address.
Nothing in `rdpnanoTransport.dll` or `rdclientax.dll` requests stack 8 or 9, so how a Windows App session reaches the bridge was not found.

IronRDP's bridge (`ironrdp_rdpnano::bridge`, driven by `ironrdp_rdpnano_tokio::bridge`) implements this stack and splits the byte stream into URCP payloads made of the [stream integrity header](#stream-integrity-header) followed by a 16-bit stream sequence number and the data, reordered by that number on receipt.

### Prober

The client starts with one SYN of the lower layer's maximum packet size (600 by default), capped by `Udp.MtuMax` (1600), with `last` set.
Each 800 ms without an answer, it retries: while the probe size is at least 600, it lowers the size by 100 and sends a series of 6 SYNs of the previous size minus 0, 16, …, 80 bytes, the last with `last` set; below 600 it sends one 600-byte SYN.
After 10 retries the connection closes.
A receiver records the largest SYN, and only a SYN with `last` set moves the exchange on: the server answers the client's SYN with its own SYN, the client answers that with a SYN-ACK carrying the largest size it received, and the server answers with its SYN-ACK.
The client also treats any packet of another payload type as the end of the exchange.
The context lowers the MTU by 16 for the shared-port layer.

### DTLS

The client is the DTLS client (Schannel `Microsoft Unified Security Protocol Provider`, no protocol version or cipher restriction, manual certificate validation).
It presents a certificate only with `MutualAuthentication`.
It accepts the server certificate when it equals `Tls.ExpectedServerCert`, the certificate of the TCP connection's TLS, compared byte for byte; otherwise it falls back to `Tls.CertificateValidator` and fails with "Certificate validation failed".
Records ride as RTP payloads with nothing prepended; the DTLS MTU starts at 1096.
IronRDP uses `dimpl` for DTLS and pins the server certificate the same way, without the validator fallback.

### Keepalive

The bridge's keepalive filter uses the [keepalive](#keepalive) layout; a keepalive with the configuration (`0x1`, and `0x8` with the MTU block) is acknowledged, and a close flag or a `maxReceivedSize` of `0xFFFFFFFF` closes the connection.
The filter's constructor (`UDPKeepALiveFilter`, `0x1801AE04C`) reads these properties, with these defaults:

| Property (`Microsoft::Basix::Dct.KeepAlive.`) | Default |
| --- | --- |
| `HandshakeEnabled` | true |
| `HandshakeInterval` | 100 |
| `HandshakeMaxAttempts` | 5 |
| `Interval` | 100, stored unscaled |
| `Timeout` | 1000, multiplied by 1000000 (milliseconds to nanoseconds) |
| `GracePeriodDuration` | 0, same scaling |
| `GracePeriodTimeout` | 1000, same scaling |

The unit of `Interval` and `HandshakeInterval` was not traced, nor whether the bridge's stack description overrides these defaults, nor which keepalives carry the configuration.
The side transport has no keepalive layer: its raw UDP filter closes after the 17-second network inactivity timeout.
IronRDP sends a keepalive without configuration every second, acknowledges a configuration, and closes after 17 seconds of silence, the client's default network inactivity timeout.

### Shared-port close

A connection closes with a payload type 102 packet of 4 bytes: the connection ID (u16) then `0xDEAD` (u16).

## Side transport signaling

Once the RDP connection runs over its main transport, the side transport (ICE, the rendezvous link and the direct UDP link to the listener) is negotiated inside it, over the `CONCTRL` static virtual channel (`rdclientax.dll`, sender `0x1804E4ED0`, dispatcher `0x1804762F0`):

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `type`: 21 |
| 2 | 2 | 0 |
| 4 | 4 | `sidebandType`: message type in bits 0 to 3, source in bits 4 to 7 (0 ICE, `0xF` SMILES and rendezvous), ICE epoch in bits 8 and 9 |
| 8 | 2 | `version`: 1 |
| 10 | 2 | `length` |
| 12 | `length` | UTF-8 JSON, not NUL-terminated |

The receiver rejects a PDU shorter than 13 bytes, with another version, or shorter than `length + 12`.
This crate also refuses a `length` of 0, on both sides: such a PDU carries no message, and a 12-byte one is refused by the receiver.
ICE message types are 0, the [session description](#ice-session-description), 1 and 2 (relay cloning information and control, used with `TurnCloningMode`).
An epoch equal to the current one or the next is accepted, and a repeated description is ignored.
SMILES sideband operations (`0xF` source, when `UseSidebandSmilesOperations` is on) carry JSON with `id` and `mode`; the rest of their content was not recovered.

`CONCTRL` type 22 configures the side transport: at least 16 bytes, `version` u16 1 at offset 8, `count` u16 at offset 10, `count` u32 entries from offset 12, the first being the ICE port range.
Bytes 2 to 7 were not recovered.

The dispatcher hands a type 21 PDU to `CMTStackMgr::OnIcePeerSidebandData` (`0x180339160`, "ICE remote candidates received over Connection Control VC") with the sideband type, the version, the JSON and its length.
When the side transport object (`ICETransport`, the `TsSideTransport` plugin) exists, it passes the JSON to its `WriteSideBandData` (`0x1804E6E40`), which forwards it to the Nano side transport (`OnSignalingChannelDataReceived`); otherwise it stores the JSON as the `ICEInitialPeerCandidateList` property, which `TsSideTransport::Connect` (`0x1804E3350`) reads when it creates the side transport.
The client sends its own description (`SendSignalingChannelData`, `0x1804E4ED0`, "ICE: Sending peer candidates PDU over ConnectionControl VC") as soon as its candidates are gathered, unless `StartDirectlyWithSideTransport` is set: then it keeps them (`m_initialIceCandidates`) and sends them from `WriteSideBandData` after the first description of the session host arrives.
Without `StartDirectlyWithSideTransport` the two descriptions therefore travel in either order.
A description longer than 65535 bytes is not sent ("ICE local candidates json exceeds the maximum size, ignore.").

### Connection control channel

The client always loads the `CONCTRL` static virtual channel (`0x180899AD0`, "Failed to load CONCTRL SVC plugin"), the first static channel it creates.
Every PDU starts with a u16 `type` and a u16 the client writes as 0.
Its dispatcher (`0x1804762F0`) handles types 2, 3, 5, 6, 7, 10 to 13, 16 to 19, 21 to 23, 25, 27, 29, 32, 34, 35, 37, 38 and 40 to 43.

#### Capabilities

When the channel opens (`0x180475BF0`) and `AuthOverConnectionControlVersion` is below 2, the client sends a capabilities advertise PDU (`0x1804795A0`), type 1, followed by its capability sets; the constructor (`0x180474380`) creates one:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `magic`: `0x53504143` (`CAPS`) |
| 4 | 4 | `version`: 1 |
| 8 | 4 | `length`: 16 |
| 12 | 2 | `maxPduType`: 43 |
| 14 | 2 | 1 |

The advertise PDU is therefore the 20 bytes `01 00 00 00 43 41 50 53 01 00 00 00 10 00 00 00 2b 00 01 00`.

The session host answers with a capabilities confirm, type 2 (`0x1804798E0`).
Its parser (`0x180473B20`) reads a set from offset 4: it requires at least 12 bytes, the `CAPS` magic and a non-zero length that fits, and takes the set when the client has one of the same version that is no longer.
The handler then requires `version` 1 and `length` 16, stores the u16 at offset 12 and the u16 at offset 14 of the set, and caps the first with 43: that is the negotiated version.
Any failure closes the channel ("ConnectionControl channel capabilities negotiation failed. Closing the channel.").
Once the set is taken, `0x18047A320` marks the channel active ("Received valid initialize PDUs. ConnectionControl VC is ready to be used."), hands the negotiated version to the core, and with `SkipLegacyProtocol` sends the connect provider indication.
Until then the dispatcher rejects every type but 2, 38 and 40.
The client asks the core for the channel with the type it is about to send (types 21 and 30) and does not send when it is refused ("CONCTRL VC is not available or ICE info PDU is not supported"); the core's check (vtable `+768`) was not traced.

#### Initiate Multitransport Request over `CONCTRL`

Type 23 ("Received Multitransport Initiate Request.") carries the body of the MS-RDPBCGR Initiate Multitransport Request PDU from offset 4: the dispatcher requires at least 28 bytes and passes the bytes after offset 4 to the same handler as the MS-RDPBCGR PDU (`0x180337FA0`, slot `+40` of the `CMTStackMgr` interface whose slot `+96` is `OnIcePeerSidebandData`).
See [Initiate Multitransport Request data](#initiate-multitransport-request-data).

#### Channel transfer

Type 29 ("Received Virtual Channel Transfer Request.") moves virtual channels to the side transport's tunnels; the dispatcher requires at least 16 bytes and calls `OnChannelTransferRequest` (`0x1803BFE50`) with the u16 at offset 4, which it does not read, the u16 `count` at offset 6 and the lists from offset 8.
Each list is:

| Size | Field |
| --- | --- |
| 2 | `tunnelType` |
| 2 | `channelCount` |
| 4 each | `channelCount` channel IDs |

For each list, `SwitchChannelTransport` (`0x1803C0790`) looks the tunnel up among the multitransport stacks (`0x1803C1970`, then `CMTStackMgr` slot `+88`, `0x180339DE0`, which compares it with the value each stack entry got from its stack's `+64` method) and moves each channel whose ID is below the size of the client's channel table to it, keeping the one named `conctrl` for last.
After the last list ("Virtual channels to side transport complete. Scheduling sending of channel transfer response PDU over CONCTRL") the client sends type 30 (`0x1803C0BF0`), then moves `CONCTRL` itself ("Transferring CONCTRL VC to side transport as well."):

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 2 | `type`: 30 |
| 2 | 2 | 0 |
| 4 | 2 | 0 |
| 6 | 2 | `count` |
| 8 | 2 each | `tunnelType` of each list of the request, in order |

A failing switch ends the request without a response ("Connection Control Channel Transfer Request - SwitchChannelTransport failed").
This is the `CONCTRL` counterpart of the MS-RDPEDYC Soft-Sync Request and Response, whose names the client's logs use ("SendSoftSyncResponseOverConnectionControl failed").
Which of the two a session host uses for the side transport cannot be told from the client, which handles both.

`ironrdp_rdpnano::conctrl` implements the capabilities, type 23 and the channel transfer PDUs.

### Listener link

The direct UDP link to the listener (`udpPort` of the orchestration, 3389 by default, at the RDP host) opens with a 38-byte `ClientRequestOpen`: the [rendezvous handshake](#rendezvous-link) request followed by the 32-byte security cookie hash.

## Rendezvous link

`clientRendezvousLocation` is a rendezvous service URI, not an ICE signalling server.
`rdpnanoTransport.dll` reaches it through `RendezvousSource` (configured at `0x18012446C`), which reads these properties:

| Property | Value |
| --- | --- |
| `Dct.Tcp.ConnectAddr` | the rendezvous URI |
| `Rendezvous.AadIdAuthToken` | the bearer token |
| `Dct.ActivityId` | 16 bytes |
| `Rendezvous.ActivityHint` | the activity hint |
| `IsServerConnection` | false on the client |

`rdclientax.dll` passes them as a three-string array (`0x18040CDA0`): the orchestration's `clientRendezvousLocation` (stored at `0x180423AA0`), a token, and `ms-wvd-hp:` followed by the `HostPoolId` property (`0x180407FF0`, "TSAlloc m_pwszCustomerHintHeaderValue failed!").

The token is the user's claims token, the bearer of the orchestration request.
`WVDConnectionOrchestrator::OnIoReadDataCompleted` (`0x180423AA0`) copies it from `m_spUserClaimsToken` (orchestrator offset 18480) into the orchestration result next to `clientRendezvousLocation`, and `0x18040CDA0` reads the two neighbouring fields into the first two strings of the array.
`WVDConnectionOrchestrator::HandleHttpUnauthorizedCode` (`0x180421740`) sets `m_spUserClaimsToken` when the orchestration service answers 401: it gets a token from `GetClaimsToken` ("Failed GetOrgIdClaimsToken."), strips an `ADAL-OOB=` prefix, stores it, and resends the orchestration request through `SendHttpRequest` (`0x18041AFC0`) with that token, which sends it as `Authorization: Bearer <token>`.
The rendezvous request therefore carries the same Microsoft Entra access token as the orchestration request; IronRDP obtains it as the AVD gateway token (`crates/ironrdp-client/src/avd.rs`).

`CreateChannel` (`0x180127C90`) sends the request through Basix `HTTPDownload` (`0x180120F90`, `0x18029D3B0`).
The method is `GET` unless the request body is non-empty, and the rendezvous request passes an empty body, so the request is a `GET` with no body; the `multipart/form-data` content type in the same function is used only for a body.
The request carries these headers:

| Header | Value |
| --- | --- |
| `Connection` | `keep-alive` |
| `Accept` | `*/*` |
| `Host` | from the URI |
| `User-Agent` | `libnano` from `HTTPDownload`, and `rdpnanotransport.dll/1.2.3.4 (generic 0.0.0.0)` from the caller (initializer `0x180006430`); which one is sent, or whether both are, was not determined |
| `X-MS-User-Agent` | `rdpnanotransport.dll/1.2.3.4 (generic 0.0.0.0)` |
| `X-MS-Correlation-Id` | base64 of the 16 `Dct.ActivityId` bytes (header name initializer `0x180006470`) |
| `X-MS-Rendezvous-Side` | `client` (header name initializer `0x180006820`) |
| `Authorization` | `Bearer ` followed by the token |

The response is read at `0x180128C1C` into a property tree; see [Rendezvous service](#rendezvous-service) for its fields.
The client then opens a WebSocket (Basix `WebSocketDCT`, or `WinHttpWebSocket` when `UseOsWebsocketApi` is set) to `gatewayLocation` with these headers:

| Header | Value |
| --- | --- |
| `User-Agent`, `X-MS-User-Agent` | as in the rendezvous request |
| `Cookie` | `gatewayLoadBalancerToken` |
| `X-MS-Correlation-Id` | as in the rendezvous request |
| `RDG-Auth-Scheme` | `CONNID` |
| `RDmiGatewayToken` | `gatewayConnectionToken` |
| `RDG-Connection-Id` | `connectionId` |
| `ms-wvd-activity-hint` | the activity hint |
| `X-MS-Rendezvous-Side` | `client` |

Each link write is one RFC 6455 frame (`0x1801E9FD0`): FIN set, binary opcode (`0x1802DA1D8`, `0x1802D91A4`), masked with a key from an mt19937 generator, with the RFC 6455 7, 16 and 64-bit length forms (`0x1802D9928`).
The link opens with a 6-byte handshake: `magic` u32 `0x34A867FA`, then `kind` u16, 1 for `ClientRequestOpen`, sent by the client when the WebSocket opens (`0x18012E1B0`), and 2 for `ServerRespondOpen`, after which the link joins SMILES (`0x18012D910`, `0x180125EC0`).

## SMILES V3 header

SMILES aggregates the rendezvous link, the ICE pairs and the listener link, and moves the RDP stream to the first ICE link that joins a pool of rendezvous links only.
Each packet on a link starts with:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `flags`: `0x01` data, `0x08` sync, `0x10` primary link announcement, `0x80` extension |
| 1 | 2 | `counter` |
| 3 | 2 | `codedSendTime` |
| 5 | 1 | `extensionLength`, with `0x80`: bytes from the extension flags to the end of the extension |
| 6 | 2 | `extensionFlags`, with `0x80` |

The extension blocks follow in this order, each present with its flag: `0x02` clock offset (u16); `0x01` sync (three u16: sends in the last interval, delay, peer link ID); `0x04` switch information (u8 reason, u8 count, `count` u16 contexts); `0x08` operation (u8 mode, u16 ID); `0x10` primary link ID (u16); `0x20` primary epoch (u8).
A block that runs past `extensionLength` is rejected ("SmilesV3 extension header corrupted").
The send path (`0x18028DA68`) writes the header and the extension blocks in this order and hands the packet to the link; the receive path (`0x180287404`) parses from byte 0.
The packet from the layer above follows the header; see [Side transport stack](#side-transport-stack).

### SMILES V3 link rules

Sending (`InternalQueueWrite`, `0x180278B10`, then `Send`, `0x18028DA68`):

- Every packet goes to the primary out link; without one it is dropped ("smilesV3:InternalQueueWrite: NO primaryLink and drop").
  The first link added becomes the primary out link ("smiles: initially Set primary outLink to the first link"), and V3 starts a switch when the first ICE link joins a pool holding only rendezvous links.
- `counter` is `_InterlockedIncrement16` of a field the constructor sets to 0 (`+3088`), so the first packet carries 1 and every link shares the counter.
- `codedSendTime` is the low 16 bits of the milliseconds since the aggregator started (`+3152`).
- `flags` is `0x01`, or `0x89` (data, sync, extension) when the packet is also copied to secondary links; `0x92` is added when the link has a peer link ID to announce (`+264` non-zero).
- `Send` turns the header flags into extension blocks: `0x08` adds the sync block (and the clock offset block when the clock offset is known), `0x02` adds the switch information block when switch contexts are pending (`+3240`), and `0x10` adds the primary link ID and primary epoch blocks (extension flags `0x30`, 3 bytes).
- When the current time passes `m_nextSecondaryLinkFireTime` (`+3080`), the same packet, with the same counter, also goes to every other open link with flags `0x88` (`0x9A` with a peer link ID); the next fire time is the current time plus 0.98 times the interval at `+3064`, plus 100 ms when the packet asks for it.
- A sync probe without user data carries flags `0x8C` (`0x1802726E0`).

Receiving (`0x180287404`, reached from the per-link callback `0x180281F60` through `0x1802820D0`):

- The header is parsed from byte 0; a block running past the extension is dropped ("SmilesV3 extension header corrupted! drop the packet").
  Any link may deliver data.
- A sync packet (`0x08`) whose counter equals the current sync counter (`+3120`) is a copy already received on another link: it is logged ("on peer-primary link received sync with same current counter", or peer-secondary) and not delivered.
  A sync packet with an older counter has its sync information ignored ("received sync with older counter, compared to the current sync counter, ignore"); whether its payload is delivered was not traced.
  A newer sync counter becomes the current one.
- The rest of the packet goes up (`0x1801CF468`) when flag `0x04` is clear and the packet was not such a copy.
- The receiver also tracks the peer's primary link ("peer has just switched its outPrimary Link", "LinkSwitchConfirmed", "InPrimarySwitchRendezvousToIce").

How the receiver extends the 16-bit counter for its comparisons was not traced.
`ironrdp_rdpnano::smiles::{SmilesSender, SmilesReceiver}` implement these rules for an aggregator with a single link, which needs neither copies nor switches; IronRDP extends counters around the highest one received.

## Side transport stack

`RdpSideTransport` (`rdnanolib`, `RdpSideTransport.cpp`) builds the AVD side transport in `0x180103F78`:

1. It reads `Microsoft::Basix::Dct.ICE.Smiles.Version`; 3 selects SMILES V3 and any other value `SmilesDisabled`.
2. It creates the [raw UDP filter](#raw-udp-filter) over SMILES (`Microsoft::RdpNano::CreateRawUdpRdpTransportFilter`, `0x180137DF4`).
3. It creates the [rate controller host](#rate-controller-host) over the filter (`0x1800FDD90`).

`RdpClientSideTransport::WriteData` (`0x180049CE0`) passes through `0x180105420` ("Write (RdpSideTransport)") to `RawQueueWrite` (`0x180102D4C`), which calls the rate controller.
`IRdpSideTransport::SetLinkFilter` (`0x180103670`) does nothing by default, so nothing sits between a link and SMILES.
A link packet is therefore:

| Layer | Content |
| --- | --- |
| [SMILES V3 header](#smiles-v3-header) | 5 bytes or more |
| [Raw UDP filter](#raw-udp-filter) | The rest of the packet, framed with the flag byte at offset 7 |
| [URCP header](#urcp-header) | Payload type 35 |
| Data | RDP bytes |

Payload type 35 framed by the raw UDP filter is byte for byte an MS-RDPEUDP2 packet behind its prefix byte, and the URCP header is the MS-RDPEUDP2 header, so below SMILES the side transport is RDP-UDP version 3, opened by the MS-RDPEUDP SYN exchange of [UDP handshake](#udp-handshake).

On an ICE link, `STUNMessage::PeekTypeAndTransactionId` (`0x1802DEA74`) takes a datagram as STUN when it has at least 20 bytes, the top two bits of byte 0 are clear, and either bytes 4 to 7 hold the RFC 5389 magic cookie `0x2112A442` with a length that is a multiple of 4, or an MS-TURN `MAGIC-COOKIE` attribute (type `0x000F`, length 4, value `0x72C64BC6`) sits at offset 20.
Everything else goes to SMILES (`icecore.cpp`, `0x180240660`, which also removes a TURN ChannelData header).

The RDP-UDP version 3 path of the main connection uses the same pieces: `CUdpStream::InitializeInstance` (`rdclientax.dll`, `0x1801923E0`) calls `CreateRdpUdpStreamWrapper` with version 11 and logs "Fall back to UDP v2" on failure; `CRdpUdpStreamWrapper::Initialize` (`0x1800311F0`, "rdpudp_syn_byte_offset=%d, shortcut handle=%p") puts the same rate controller host over `RdpUdpTransportAdapter` (constructor `0x180028104`, same payload type table and timeout), whose packets reach SMILES through `IceWrapperImpl::RegisterShortCut` (`0x1800D6860`) and `0x180034670`.
The adapter frames packets the same way (`0x18003784C` sends, `0x180032C60` receives and drops a handshake packet).

### Raw UDP filter

The constructor (`0x1801372C4`, filter name `rdpudp`) sets:

| Setting | Value |
| --- | --- |
| Flag byte offset | 7, the index of the `0x01` byte in the constant `0x0100000000000000` |
| MTU, both directions | 1232 |
| Own initial sequence number | Random (`mt19937`) |
| Inactivity timeout | 17000 ms, or `Transport.NetworkInactivityTimeoutMs` |
| FIN magic word, version | `0x5577668844994321`, 1 |
| Payload type table | 35, 96, 97, 98, 99, 100, 101, 102, 104, 106 at indices 0 to 9 |

The flag byte holds bit 0, set only in handshake packets, the payload type index in bits 1 to 4, and `min(length, 7)` in bits 5 to 7.
The sender (`0x180139350`) moves the payload byte at offset 6 to the front and writes the flag in its place, which is the MS-RDPEUDP2 §3.1.1.1.5.1 transform, so the packet is one byte longer than the payload.
The receiver (`0x180139CA0`) requires at least 8 bytes.
With bit 0 set the packet is an MS-RDPEUDP SYN or SYN+ACK, ignored once the link is open ("UDP handshake retransmission packet received. Ignoring").
With a length below 7 it reads that many bytes from offset 1; otherwise it moves byte 0 back to offset 7 and reads from offset 1.
Payload type 106 is a [FIN packet](#fin-packets); the others go up the stack.

For a payload shorter than 7 bytes the sender writes the payload at offset 0 and the flag at offset 7 of an 8-byte packet, while its own receiver and the adapter's both read from offset 1.
IronRDP follows the receivers, whose layout is also MS-RDPEUDP2's, and rejects payload type indices 10 to 15.

States (offset `+1176`): 0 initial, 1 client SYN sent, 2 server waiting for the first data packet (8000 ms), 3 open, 4 closing.
The server reaches state 3 on the first data packet ("First data packet arrived. UDP handshake has completed.").

### UDP handshake

The client (`0x18013CC40`) enters state 1, arms a 50 ms timer and sends its SYN (`0x18013F158`), unframed and zero-padded to 1232 bytes:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | `snSourceAck`: `0xFFFFFFFF` |
| 4 | 2 | `uReceiveWindowSize`: 64 |
| 6 | 2 | `uFlags`: `0x1801` (SYN, CORRELATION_ID, SYNEX) |
| 8 | 8 | `RDPUDP_SYNDATA_PAYLOAD`: initial sequence number, both MTUs 1232 |
| 16 | 32 | `RDPUDP_CORRELATION_ID_PAYLOAD`: the transport's `ActivityId` GUID with `Data1`, `Data2` and `Data3` big-endian, then 16 zero bytes |
| 48 | 4 | `RDPUDP_SYNDATAEX_PAYLOAD`: `uSynExFlags` 1, `uUdpVer` `0x0101` |
| 52 | 32 | `cookieHash`: the `RawUdpRdpFilter.SecurityCookieHash` property with each 4-byte group reversed |

The fields are big-endian, as MS-RDPEUDP §2.2.2 defines them.
The low byte of `uFlags` sits at offset 7, so the SYN flag is bit 0 of the flag byte.
The server's SYN+ACK (`0x18013F68C`) carries the client's initial sequence number in `snSourceAck`, window 64, `uFlags` `0x1005` (SYN, ACK, SYNEX), its own `RDPUDP_SYNDATA_PAYLOAD` and an `RDPUDP_SYNDATAEX_PAYLOAD` of flags 1 and version `0x0101`, padded to the smaller MTU.
The client (`0x18013CFE0`) drops a SYN+ACK without both flags or whose `snSourceAck` is not its initial sequence number ("Dropping spurious packet"), keeps the server's initial sequence number and the smaller MTU (`0x1801384E4`), and fails on a version other than `0x0101` or without the version flag ("UDP connection SYN-ACK Invalid Version", `0x180138760`).
What the 50 ms timer (`0x18013DC80`) retransmits, and how often, was not traced.

`RdpClientSideTransport::Connect` (`0x180047B50`) takes the activity GUID and an `RdpNanoSecurityCookieHash` from its caller, the `TsSideTransport` plugin of `rdclientax.dll`; `RdpSideTransport::Connect` (`0x1800FB6F0`) copies those 32 bytes unchanged into the `RawUdpRdpFilter.SecurityCookieHash` property.

The cookie hash comes from the MS-RDPBCGR Initiate Multitransport Request PDU (`rdclientax.dll`, handler `0x180337FA0`):

1. The handler passes the 16-byte `securityCookie` at offset 8 of the PDU to `CreateHashFromMTCookie` (`0x1801D8E20`, `RdpUdpLocalEndpoint.cpp`), which hashes it with `CryptCreateHash` algorithm `0x800C` (SHA-256), checks for a 32-byte result ("returning hash size other than 32 as expected for SHA-256") and reads the digest with `CryptGetHashParam`.
2. It stores the digest as eight DWORD properties `MultiTransportCookie0` to `MultiTransportCookie7`.
3. `TsSideTransport::Connect` (`0x1804E3350`) reads them back into 32 contiguous bytes ("MTTransport: Getting cookieHash from the property TS_PROP_CORE_MT_COOKIE to CONN_PROPERTY_MT_COOKIE_HASH").

With `StartDirectlyWithSideTransport` and `GatewayBrokeringType` 1 there is no Initiate Multitransport Request, and the stack builder (`0x180872E70`) sets the eight properties to the fixed DWORDs -137905918, 1027496575, -836435558, -383046628, 198661719, -590514978, -1422698016 and 1893536575, the bytes `02b9c7f7 7f5a3e3d 9a0125ce 1c2c2be9 5756d70b de74cddc e05933ab 3f13dd70`.
These are not the SHA-256 of 16 or 32 zero bytes or of an empty input.

The same handler reads `requestedProtocol` (u16 at offset 4) and the reserved field at offset 6: bit `0x1` with a PDU longer than 24 bytes means ICE candidate data follows, and bit `0x2` means a custom port range in the last 4 bytes (big-endian u16 pairs); otherwise the `ICEPortRange` property applies.
See [Initiate Multitransport Request data](#initiate-multitransport-request-data) for what the client does with the data.
IronRDP computes the property with `raw_udp::cookie_hash_property` and exposes the fixed value as `raw_udp::START_DIRECTLY_COOKIE_HASH_PROPERTY`.

### Rate controller host

`0x1800FDD90` creates `Rcp::UDPRateControllerHost` with these properties ("[FEC-DIAG] CreateUDPRateControllerHost: FEC-writer decision"):

| Property | Value |
| --- | --- |
| `RateController.Type` | 5 (URCP) |
| `ClientConnectionId`, `ServerConnectionId` | A process-wide counter and that value plus 1 |
| `IsServerConnection` | The role |
| `Bridge.EnableDTLSOverUDP` | false |
| `FixedRate` | -1 |
| `FecQueueModeServerToClient` | Set with FEC |
| `RawQueueMode` | true, except on a server with FEC |
| `SkipInitialHandshake` | true |
| `BandwidthFloor` | 256 |

Without FEC, `RawQueueWrite` (`0x180102D4C`) copies the RDP bytes and calls the host's raw write (vtable `+224`, `0x1801DE030`), which queues them to the host's `SequencerWriter` (`0x1801DDDB4`).
The writer's `OnWritable` (`0x1801DD680`, through `0x1801DD370`) coalesces and splits the queued bytes into URCP packets:

- payload type 35 and delivery mode 2 (guaranteed);
- at most `UdpMTUMax − 136` bytes of stream data in each packet;
- a 16-bit stream sequence number from `+10096`, which the constructor (`0x1801D6EF8`) sets to 1 and which wraps from 65535 to 1, so 0 is never sent.
  The reader drops 0 outside FEC ("SequencerReader: received seqnum==0 packet outside FEC mode; dropping").

The sequence number and the optional [stream integrity header](#stream-integrity-header) are written in front of the data by `0x1801D9EE8`.
The host's sequencer mode (vtable `+144`, `0x1801DEDC0`) sets the writer's trace-only checksum flag for mode 1 and the header flag for mode 2, and the reader the same way.
`RdpSideTransport::Connect` (`0x1800FB6F0`) passes mode 2 when the creation flags hold `0x10`, mode 1 for `0x02`, and 0 otherwise.
`TsSideTransport::Connect` sets `0x10` from the creation parameters' `enableSequencerHeader`, which `WVDOrchestrationLauncher::OnOrchestrationCompleted` (`0x18040B7B0`) takes from the orchestration's `EnableSequencerHeader` and passes to `0x18040CDA0` ("enableSequencerHeader ..., enableFecMode ...").

A payload of payload type 35 on the side transport is therefore the 7-byte integrity header when `EnableSequencerHeader` is on, the 16-bit sequence number, then stream bytes: the framing of IronRDP's [TCP/UDP bridge](#tcpudp-bridge), except that the sequence numbers start at 1 and skip 0.
`UdpMTUMax` is `GetUdpMTUMax` (`0x180031164`), which reads `Microsoft::Basix::Dct.Udp.MtuMax` with a default of 1368.
`OnWritable` passes it a property tree it has just constructed empty, so it always gets 1368: each packet takes at most 1232 bytes of stream data, and the writer sends a packet as soon as it holds 1232 bytes (`v36 - 136 == v38`), or when the queue is drained.
`ironrdp_rdpnano::side_stream` implements this framing, with `UDP_MTU_MAX` and `MAX_CHUNK_SIZE`.

## What the side transport carries

When the side channel connects, `rdclientax.dll` (`0x18039EBC0`, which opens the `DVC_channeltype_side` channel) reads `StartDirectlyWithSideTransport`.

Without it, the connection stays on the gateway and the side transport becomes an MS-RDPEMT multitransport tunnel:

- `0x1803540E0` sets `SideTransportType` from `MTProtocol` (the property `UDPTransportConnected` reports true for types 1 and 4).
- The tunnel filter (`CMTTunnelFilter`, `0x18039ABC0`, over `CMTFilterTransport`, with `CMTVCFilter` above it) starts with `0x18039B4A0`, which sends a Tunnel Create Request (`0x18039CCE0`): a 28-byte buffer with action 0, `payloadLength` 24, `headerLength` 4, `RequestID` from `MTRequestId`, a reserved u32 of 0 and 16 bytes of cookie from the filter (`+2272`), as MS-RDPEMT §2.2.2.1 defines it.
- Received payloads (`0x18039CA30`) with action 1 complete the create exchange (`0x18039CFA0`); action 2 delivers the data after `headerLength` bytes ("CMTTunnelFilter::ProcessPayload Received Side Transport size=%lu"); other actions fail ("Unknown Action Code in incoming Payload.").
- Sent data (`0x18039C660`) gets a 4-byte header: action 2, flags 0, `payloadLength`, `headerLength` 4.

With it (`GatewayBrokeringType` 1), the stack builder (`0x180872E70`) starts the connection on the side transport's handler (`xmmword_1809E45E8`) instead of the gateway (`unk_1809E44C8`) or TCP (`unk_1809E4078`) handler, the tunnel filter sends no create request and records direct mode (`+2268` = 2), and `0x18039EBC0` starts the core state machine (`0x180375180`).
With `SkipLegacyProtocol` that function creates the `conctrl` channel and sets `SideTransportType` to 1; without it, it posts event 101 (`0x180349730`, state machine event 1), the legacy connection sequence.

### Security layer

The multitransport stack is the same over the side transport as over RDP-UDP.
The Initiate Multitransport Request handler (`0x180337FA0`) maps `requestedProtocol` 1 (`INITITATE_REQUEST_PROTOCOL_UDPFECR`) to `MTProtocol` 1 and 2 to 4, sets `MTRequestId` and `MTProtocol`, and calls `CMTStack::InitializeInstance` (`0x1803530E0`) with the request ID, the protocol and the request's 16-byte `securityCookie`.
That function builds the stack from the bottom up:

1. `CMTFilterTransport` (`0x1803A1A60`), whose `Connect` (`0x1803A2520`) starts the transport stack ("Transportstack StartConnect failed").
2. For `MTProtocol` 1, the TLS filter `CTscSslFilter` (`0x1804541B0`, multitransport mode) ("SSL Filter push failed!"); for 4 the stack fails with "DTLS is not supported by the OOB client.".
3. `CMTTunnelFilter` (`0x18039A960`), whose constructor (`0x18039ABC0`) copies the `securityCookie` to `+2272`, the cookie of the Tunnel Create Request.
4. `CMTVCFilter` (`0x18039E190`).

In direct mode the main stack (`0x18034C1A0`) passes a zero cookie.
In multitransport mode the TLS filter (`0x180455610`) requires `MTProtocol` 1 ("MultiTransport must be UDPFECR to use SSL Win8 M2!") and negotiates plain TLS without CredSSP.
It then compares the server certificate byte for byte with the main transport's (`0x18045C280`) and fails on a mismatch ("The server certificate on the side (UDP) transport does not match the one we received from the Main Transport!").

The transport under `CMTFilterTransport` is `CMTTransportStack` (`0x180791B90`).
Its `StartConnect` (`0x180792600`) picks the side transport's handler (`xmmword_1809E45E8`, created by `TSCPluginCreate_TsSideTransport`, `0x1804E2060`) when `GatewayBrokeringType` is 1 and both `EnableOptimizedUdpStack` and `UseURCPSupported` are set ("Optimized UDP stack is enabled."), and the RDP-UDP handlers otherwise.
The TLS bytes therefore travel in the side transport's [stream](#side-transport-stack) over SMILES.

#### Initiate Multitransport Request data

The Initiate Multitransport Request handler logs "Multitransport Initiate Request includes ICE candidates data" when bit 0 of the request's `reserved` field is set and the PDU is longer than 24 bytes, and bit 1 selects a custom port range.
The handler reads nothing else after the 24 bytes: with both bits set and more than 28 bytes (`v90 <= 0x1C` skips it, so exactly 4 extra bytes are not read), it byte-swaps the u16 at `length − 4` into the minimum port and the u16 at `length − 2` into the maximum; it then subtracts 24 from the length and never reads that length again.
With bit 0 clear it reads the `ICEPortRange` property ("ICE custom port range was received over Connection Control VC"), which `CONCTRL` type 22 sets.
It gathers local ICE candidates with that range ("ICE: Starting local candidates collection", `StartNanoIceInitialization`) only when `EnableOptimizedUdpStack` is off.
The session host's candidates therefore never come from this PDU: they arrive as the ICE session description of `CONCTRL` type 21 (see [Side transport signaling](#side-transport-signaling)), and the side transport's `Connect` reads them from the `ICEInitialPeerCandidateList` property when they arrived first.
The handler also accepts the PDU over `CONCTRL` (type 23).

Once the tunnel is up, the client moves its dynamic virtual channels to it with the `CONCTRL` channel transfer PDUs of [Channel transfer](#channel-transfer) (`0x1803BFE50`, "Transfering virtual channels to side transport (except CONCTRL)").

## ICE session description

ICE message type 0 carries the session description (written by `ICECore::OnCandidatesGathered`, read by `0x1802341D8`), pretty-printed with every value as a string:

```json
{ "Version": "1", "Username": "<ufrag>", "Password": "<pwd>", "PacingMs": "50", "StunTimeoutMs": "500", "StunRetryCount": "7",
  "Candidates": { "count": "1", "0": { "transportAddress": "192.0.2.1:50000", "...": "..." } } }
```

The reader rejects a version other than 1, an empty user name or password, and a description without candidates; `PacingMs`, `StunTimeoutMs` and `StunRetryCount` are optional.
`Candidates` is an object with a count and keys `0` to `count − 1`.

| Candidate key | Content |
| --- | --- |
| `transportAddress`, `baseAddress`, `serverAddress` | `ip:port`, or `[ipv6]:port` |
| `natAddress` | Same form, optional |
| `ipv6` | `1` or `0` |
| `type` | 0 host, 1 server reflexive, 2 peer reflexive, 3 relayed, 4 manual |
| `addressType` | Address class, 0 to 9 (9 invalid) |
| `priority`, `foundation` | Numbers |
| `transport` | `udp` by default |
| `tunnelTransport` | Only when it differs from `transport` |
| `relayStandard` | Only for relayed candidates: `RFC8656` or `MSTURN` |

The client is ICE-controlled (it sends `ICE-CONTROLLED`) and the session host controls.
IronRDP's `ironrdp_rdpnano_tokio::ice` translates descriptions to and from the SDP candidate attributes of `ironrdp-rdpeudp-tokio`'s ICE agent.

### `iceServersConfig`

```json
{ "turnServers": [{ "url": { "host": "h", "port": 3478 }, "username": "u", "password": "p", "realm": "r" }],
  "stunServers": [{ "url": { "host": "h", "port": 3478 } }] }
```

A TURN server is kept only with a host, a user name and a password.

## Orchestration

The client advertises the Nano stack in the protocol configuration it sends to the AVD orchestration service:

```json
"TransportCapabilities": {
  "RDPLegacy": { "...": "..." },
  "NanoTransportStackPrototype": { "ProtocolVersion": 1, "ProtocolVersionMin": 1 }
}
```

`ProtocolVersionMin` is omitted when 0.
The `RDPLegacy` object also carries, in order: `ProtocolVersion`, `SmilesVersion`, `SmilesVersionMin` (omitted when 0), `TurnCloningMode`, `RendezvousMode`, `TransportAutoReconnectSupported`, `TransportAutoReconnectMode` (optional), `SkipLegacyProtocolSupportedVersion`, `EnableClipboardDVC`, `EnableRdpDrDVC`, `ListenerInSmiles`, `FinPktMode` (always 2), `EnableSequencerHeader`, `EnableFecMode`, `UseSidebandSmilesOperations`.

The orchestration result selects a transport: 1 "Optimized/Legacy", 2 DirectStream, 3 NanoTransport.
With NanoTransport the client sets `NanoTransportStackEnabled` when the result enables it, and reads `TransportAutoReconnectTimeoutSeconds`, `NetworkInactivityTimeoutSeconds`, `EnableRIOTransport`, `SkipLegacyProtocol`, `StartDirectlyWithSideTransport`, `IntegrateUdpListenerConnectionInSmiles`, `AuthOverConnectionControlVersion`, `MinSendInterval`, `RdnanoBrsJson`, `HeartBeatUri`, `HeartBeatIntervalMs` and `ICEPortRange` (maximum port in the high 16 bits, minimum in the low 16 bits).
### Orchestration response

`WVDConnectionOrchestrator::OnIoReadDataCompleted` reads, among other keys, `protocolConfigResponseAsJson`, which must be a JSON string, `clientRendezvousLocation`, `iceServersConfig` and `udpProperties` (kept raw).
`ParseProtocolConfigResponse` parses the string as JSON and reads `ProtocolConfigVersion`, `TransportCapabilities` and `SecurityCapabilities`.
`ParseServerTransportCapabilities` walks `TransportCapabilities` in document order and selects a transport for each object it finds: `RDPLegacy` 1, `DirectStream` 2, `NanoTransportStackPrototype` 3, so the last one wins.
From the `RDPLegacy` object it reads `ProtocolVersion` (a string converted to a number), `SmilesVersion`, `RendezvousMode`, `TransportAutoReconnectSupported`, `TransportAutoReconnectTimeoutSeconds`, `NetworkInactivityTimeoutSeconds`, `FecLongTermRepairPercent`, `MinBandwidthFloorBps`, `TurnCloningMode`, `ClientMaxTraceLevel`, `UseSidebandSmilesOperations`, `EnableSequencerHeader`, `EnableFecMode`, `FinPktMode`, `UdpModeBitMask`, `SkipLegacyProtocol`, `IcePortBase`, `IcePortRange`, `EnableClipboardDVC`, `EnableRdpDrDVC`, `ListenerInSmiles`, `DisableOptimizedMultipathStack`, `RendezvousUseWinHttp`, `RdnanoBrsJson` and `FlightingFeatures`.
From the `NanoTransportStackPrototype` object it reads the numbers `ProtocolVersion`, `UdpModeBitMask`, `IcePortBase` and `IcePortRange`.
The client logs "OnOrchestrationCompleted on client. EnableRIOTransport ..., finPktVersion: 2 (hardcoded), enableSequencerHeader ..., enableFecMode ..., useSidebandSmilesOperations ..." with the values it applies.

IronRDP advertises the Nano capability only when the `ironrdp_nano_transport:i:1` property is set, and repeats the orchestration without it when the service selects the Nano stack.
With Nano selected, the client runs RDP over the gateway, negotiates SMILES links through the [side transport signaling](#side-transport-signaling) and opens an MS-RDPEMT tunnel over them, unless the connection starts directly on the side transport; see [What the side transport carries](#what-the-side-transport-carries).
IronRDP implements the pieces under the tunnel (`ironrdp_rdpnano::{smiles, raw_udp, side_stream}`), the rendezvous request and WebSocket upgrade headers (`ironrdp_rdpnano::rendezvous`), the `CONCTRL` capabilities, Initiate Multitransport and channel transfer PDUs (`ironrdp_rdpnano::conctrl`), and TLS with the tunnel over a byte stream, pinned to the main transport's certificate (`ironrdp_rdpeudp_tokio::stream_tunnel`).
With the `ironrdp_nano_side_transport:i:1` property, `ironrdp-client` follows the path the [host side](#host-side) offers a client that never advertises `CONCTRL` capabilities: the session host's description in the MS-RDPBCGR request, the client's in `CONCTRL` type 21, ICE over the host candidates, and the Soft-Sync Request to move the channels (`ironrdp_client::avd_nano_side`).
What is missing: the core's check before the client sends a `CONCTRL` PDU, what the [host side](#not-recovered-on-the-host) leaves open, and the direct mode's `CONCTRL` connection sequence.

`udpProperties` is read as raw JSON ("Cannot read raw UDPProps json. Not a fatal error"); its consumer was not found.

### Containment switches

`RdnanoBrsJson` is a JSON object with two objects mapping switch names (such as `Containment_Switch_RendezvousSendBuffer_62315421`) to booleans:

```json
{ "OverrideContainment": { "name": false }, "OriginalContainment": { "name": true } }
```

A switch is on when its `OverrideContainment` entry says so, else when its `OriginalContainment` entry says so, else by default.

## Rendezvous service

The [rendezvous link](#rendezvous-link) reaches the session host through a Microsoft rendezvous service that IronRDP cannot reach.
Its HTTP response is a JSON object; `0x180128C1C` reads `gatewayLoadBalancerToken`, `clientHeartBeatReply.uri`, `clientHeartBeatReply.reportInTime`, `gatewayLocation`, `gatewayConnectionToken`, `connectionId`, `gatewayDiagnosticsInfo.cluster`, `gatewayDiagnosticsInfo.region` and `clientIpAddress`.
The client then opens the WebSocket described in [Rendezvous link](#rendezvous-link).
ICE candidates do not travel over it: they go through `CONCTRL` inside the RDP connection.
`UseSidebandSmilesOperations`, `ListenerInSmiles` and `IntegrateUdpListenerConnectionInSmiles` are read from the orchestration and passed on as properties; their consumers were not traced.

### Client heartbeat

The client sends an HTTP GET to the heartbeat URI once per `HeartBeatIntervalMs`, and sends none when the URI is empty or the interval is not positive.

| Status | Action |
| --- | --- |
| 401 | Refresh the token, then continue |
| 403 | Disconnect the session when a disconnect callback is registered, else stop the heartbeat |
| 404 | Stop the heartbeat |
| 429 | Use `Retry-After` as the new interval when it is valid, else keep the interval |
| 500 and above | Wait for a backoff delay, whose computation was not recovered |
| Other | Continue at the interval |

A request that fails below HTTP is retried after the interval.
When the session stops, the client sends a final forced-disconnect request, retried until it succeeds, a retry limit or 30 seconds pass, and never retried after a 404.

## Host side

The session host's half was read from these Windows 11 24H2 files, with their public symbols; addresses are theirs:

| File | Version | Contents |
| --- | --- | --- |
| `rdpserverbase.dll` | 10.0.26100.9549 | `CONCTRL` plugin, RDP stack (`CRDPWDUMXStack`), dynamic channel manager (`CRdpDynVCMgr`) |
| `rdpbase.dll` | 10.0.26100.9711 | Multitransport listener (`CRdpMTListener`), ICE (`CRDPIce`) |
| `rdpcorets.dll` | 10.0.26100.8737 | AVD listener and its stack configuration |
| `rdpnanoTransport.dll` | 3.2503.11002.47a90a1 | ICE agent (`IRdpNanoIceWrapper`), SMILES and the stream under the tunnel (`CreateRdpUdpStreamWrapper`) |

`termsrv.dll` 10.0.26100.8115 was not read.

### Connection control on the host

`CRDPWDUMXStack::WDShareConnectionWorker` (`0x18006A054`) starts the channel right after the MCS Connect Response and the security exchange (`EarlyStartConnectionControlChannel`, `0x180103F80`, "ConnectionControl channel started early"), before the rest of the connection sequence.
`ConnectionControlPlugin::OnDataReceived` (`0x1800EC250`) takes PDUs of at least 4 bytes.
Type 1 is the capabilities advertise; it passes every other type to `CRDPWDUMXStack::ProcessConnectionControlPDU` (`0x180116E20`), which checks sizes but not whether capabilities were exchanged.
A second advertise fails ("Caps already received").
The handler keeps the u16 at offset 12 of the client's set as the client's maximum and closes the channel when it is below 19 ("Unsupported old client version").
It then writes its own maximum to that u16 and 0 to the u16 at offset 14, and `SendCapsConfirmPdu` (`0x1800EC7FC`) returns the set as type 2.
The host's maximum is 24, or 35 when bit 1 (`0x2`) of `WVD::ConnectionControlEnabledFeatures` is set (`InitializeInstance`, `0x1800EBE10`, "RDPWDUMX_CONCTRL_CONNECT_SEQUENCE is enabled").
The negotiated version is the lower maximum (`CCapsServerImpl::GetConfirm`, `0x1800D7EE4`; `SetConnectionControlChannel`, `0x18011C9F0`).
The confirm the Windows App client gets is therefore `02 00 00 00 43 41 50 53 01 00 00 00 10 00 00 00 18 00 00 00`, or the same ending `23 00 00 00` with the feature bit.
The host sends a type only when the channel is active and the type is at most the negotiated version (`IsConnectionControlActiveAndPduSupported`, `0x180109420`).

`rdpcorets.dll` reads the feature value from the AVD stack configuration (`WVDConfigurationOptions::ParseStackConfiguration`, `0x18004B75C`): `connectionControlEnabledFeatures`, with `connectionControlFlightingFeature` OR'ed in for the share of connections that `connectionControlChannelActivateThreshold` selects (`ApplyVirtualChannelAndProtocolOptions`, `0x18003B9F8`).
The AVD service supplies the configuration, so the version a production host negotiates is not known.

`ProcessConnectionControlPDU` handles, by the names its log strings give:

| Type | Minimum size | PDU |
| --- | --- | --- |
| 4 | 8 | Shutdown base channel response; a u32 0 at offset 4 shuts the TCP channel down |
| 5 | | Redirected network data |
| 8 | | Data PDU |
| 9 | | Shutdown request, answered with type 10 |
| 14, 15 | | Suppress output, refresh rectangle |
| 20 | | Deactivate |
| 21 | 13 | ICE session description, see [ICE descriptions on the host](#ice-descriptions-on-the-host) |
| 24 | 12 | Initiate Multitransport Response: the 8 bytes at offset 4, see [Response and tunnel](#response-and-tunnel) |
| 26, 28 | | Channel create and close responses |
| 30 | 10 | Channel transfer response, see [Moving channels](#moving-channels) |
| 31, 33, 36 | 22, 13, 17 | Client info, confirm active and connect provider indication of the direct mode |

It sends: 3 (`SendShutdownBaseChannelRequestToClient`), 5 (`WDCallback_SendNetworkBuffer`), 6 (`SendHeartbeatPacket`), 7 (`WDSendDisconectProviderRequest`), 10, 11 (`SetErrorInfo`), 12 (`SendStatusInfo`), 13 (`SetKeyboardIndicators`), 16 and 17 (`LogonUserW`), 18 (`UpdateAutoReconnectCookie`), 19 (`SendLogonErrorInfoToClient`), 21 to 23 (`InitiateMultiTransport`), 25 (`SendChannelOpen`), 27 (`SendChannelClose`) and 29 (`DoSoftSyncProtocol`).
`CRdpDynVCMgr::Flush` checks the support of 32, and `WDConnectDD` that of 34 and 35.

### Multitransport on the host

`CRDPWDUMXStack::EndLicensing` (`0x1801043CC`) calls `EnableMultiTransports` (`0x180104160`), which passes the client's multitransport flags to `CRdpDynVCMgr::OnMultiTransportsSupported` (`0x180138830`).
`TRANSPORT_TYPE_UDPFECR` (`0x1`) starts `InitiateMultiTransport(1)` and `TRANSPORT_TYPE_UDPFECL` (`0x4`) `InitiateMultiTransport(4)`; `SOFTSYNC_TCP_TO_UDP` (`0x200`) turns Soft-Sync on (`OnSoftSyncProtocolExtensionsSupported`, `0x180139430`).

`InitiateMultiTransport` (`0x180135280`):

1. Registers the request with the listener (`CRdpMTListener::RegisterMultiTransportRequest`, `rdpbase.dll` `0x180126CF0`), which returns its request ID and, when the connection's context holds an `ICETransport`, the local ICE descriptor: a u16 0, then the JSON [session description](#ice-session-description) (see [Host stack over ICE](#host-stack-over-ice)).
   With ICE the request times out after 120000 ms, or the `ICEConnectionTimeoutMs` policy.
2. Builds the 24-byte body: the request ID, `requestedProtocol` 1 (UDP-FEC-R) or 2 (UDP-FEC-L), a u16 0, and 16 random bytes of cookie.
3. With a descriptor, when the negotiated `CONCTRL` version allows types 21 and 22:
   - With the `ICEEnableClientPortRange` policy only, it sends type 22: `16 00 00 00 00 00 00 00 01 00 01 00`, then the u16 `ICEClientPortBase` (38300 by default) and the u16 `ICEClientPortRange` (1000 by default), as the [side transport signaling](#side-transport-signaling) layout has it.
   - It sends type 21 with `sidebandType` 0, `version` 1 and the descriptor without its first 2 bytes.

   Otherwise it sets bit 0 of the body's u16 at offset 6 and appends the whole descriptor, 2 bytes included; with the port range policy it also sets bit 1 and appends the base and the range as big-endian u16s.
4. Sends type 23 with the 24-byte body when the negotiated version allows 23, and otherwise the MS-RDPBCGR Initiate Multitransport Request (`SendInitiateMultiTransportRequest`, `0x18011BD70`) with the body and what was appended.

So the session host sends its description before the request on `CONCTRL`, and inside the request otherwise.
It makes that choice at the end of licensing: a client whose capabilities the host has not confirmed by then gets the MS-RDPBCGR request.

### ICE descriptions on the host

The host takes the client's description in two ways:

- `CONCTRL` type 21: at least 13 bytes, `version` 1 and `length + 12` at most the size.
  `CRdpDynVCMgr::OnIcePeerCandidates` (`0x180137730`) ignores `sidebandType`, prepends two zero bytes to the JSON and passes it to `CRdpMTListener::ProcessICERemoteDescriptor` (`rdpbase.dll` `0x180126C70`) for the UDP-FEC-R request; before that request exists it fails ("Invalid requestId").
- An Initiate Multitransport Response with `hrResponse` 1: `OnMultiTransportResponseReceived` passes the bytes after the 8-byte response, unchanged, to `ProcessICERemoteDescriptor` for its request ID.

`CRDPIce::OnICELocalCandidatesReady` (`rdpbase.dll` `0x18010B570`) waits up to 90000 ms for the remote description, then starts the checks (`SetCodedRemoteDescriptorAndBeginHandshake`, `0x1801104C0`).

### Response and tunnel

`CRdpDynVCMgr::OnMultiTransportResponseReceived` (`0x180138210`) gets the MS-RDPBCGR response through `WDCallback_OnMultiTransportResponseReceived` (`0x18011F174`) and `CONCTRL` type 24 from offset 4.
It needs 8 bytes, the request ID and `hrResponse`:

| `hrResponse` | Handling |
| --- | --- |
| 1 | The rest is the client's ICE description, see above |
| 0 | Marks the tunnel of that request ready for Soft-Sync ("fClientReadyForSoftSync"), nothing else |
| Other | Fails the UDP-FEC-R or UDP-FEC-L tunnel of that request (`0x83450007`) unless it is bound; another request ID is rejected |

`CRdpMTListener::OnHandshakeCompleted` (`rdpbase.dll` `0x180126150`) checks the Tunnel Create Request: `payloadLength` at least 24, and the request ID at offset 4 and the cookie at offset 12 equal to a registered request's.
`OnTunnelStreamReady` (`0x1801267D0`) binds the tunnel (`CRdpDynVCMgr::OnMultiTransportRequestCompleted`, `0x180137A40`), which without Soft-Sync starts reading it at once ("SoftSync is disabled. Starting reads on transport").

### Moving channels

`CRdpDynVCMgr::Flush` (`0x180076700`) calls `DoSoftSyncProtocol` (`0x180061360`) once its TCP queues are empty.
That function needs Soft-Sync, the UDP-FEC-R tunnel ready for data (`IsTunnelReadyForDataTransfer`), the client's `S_OK` response, the UDP-FEC-L tunnel too when it was requested, and empty TCP tunnels.
Until then, `GetTunnelTypeForVC` (`0x18000BE18`) keeps every channel on tunnel 0, TCP, when Soft-Sync is on.

When the negotiated `CONCTRL` version is at least 29, it sends type 29:

| Offset | Size | Value |
| --- | --- | --- |
| 4 | 2 | 1 |
| 6 | 2 | `count`: 1 |
| 8 | 2 | `tunnelType`: 1 (UDP-FEC-R) |
| 10 | 2 | `channelCount` |
| 12 | 4 each | IDs of the channels on tunnel 1 (`PopulateListOfVCsForTunnel`, `0x180139E4C`) |

With no channel to move the PDU is 12 bytes, which the client's 16-byte minimum rejects.
Otherwise it sends the MS-RDPEDYC Soft-Sync Request over the TCP `DRDYNVC` channel, with `SOFT_SYNC_TCP_FLUSHED`, a list for tunnel 1 and, only when the UDP-FEC-L tunnel is up too, one for tunnel 3 (`PopulateSubHeaderForTransport`).
A session therefore moves its channels with one or the other, never both.

Type 30 goes to `OnSideTransportTransferConfirm` (`0x180139180`) with the u16 at offset 4, the u16 `count` at offset 6 and the u16 list from offset 8.
For tunnel 1 or 3 it starts reading the tunnel; for 1 it also calls `OnSoftSyncResponseReceived` (`0x180116C90`, "Virtual channels transfer to UDP completed."), which can shut the TCP channel down.
The Soft-Sync Response goes through `ProcessSoftSyncPDUFromClient` (`0x180008C00`) and `ValidateSoftSyncResponse` (`0x18013BA58`).

### Host stack over ICE

`rdpnanoTransport.dll` runs the host's half of the path the client's [side transport](#side-transport-stack) opens.

ICE descriptors:

- `IceWrapperImpl::OnSetupCompleteCore` (`0x1802551E0`) writes the local descriptor as a u16 0 followed by the JSON.
- `SetCodedRemoteDescriptorAndBeginHandshake` (`0x180257850`) takes a remote descriptor only when it is at least 2 bytes long and starts with a u16 0, and parses the rest as JSON.

SMILES:

- `MakeSmiles` (`0x1800D51E0`) builds SMILES V2 for version 2, V1 for version 1 and `SmilesDisabled` for any other; this copy has no V3.
- `ParseInitializationParameters` (`0x1802559A0`) caps the `SMILES_VERSION` policy at 2, and forces version 1 when the SMILES settings come in their legacy form (bit 7 of the flags at offset 48 clear).
- `rdpbase.dll` passes legacy settings (`CRDPIce::PrepareNanoIceInitializationParameters`, `0x18010DA80`: 50, 100 and 3) unless `CRDPIce::SetSmilesConfig` (`0x180110770`) replaced them with version 2 settings and set that bit.
  `ICETransportContext_CreateInstance` (`0x180111EF0`) calls it only when given a SMILES configuration, which the AVD listener (`rdpcorets.dll`, `CUMRDPListenerReverseConnectTcpUdp::WebSocketConnectionContext::ParseRequestAndInitiateConnection`) passes for the share of connections its "SMILES activation threshold" selects.
- V1 and `SmilesDisabled` add no header: a packet goes to the link as it is, and a received one goes up as it is.
- V2 sends (`0x1800D4730`) `flags` u8, `counter` u16 and `codedSendTime` u16, the first five bytes of the [SMILES V3 header](#smiles-v3-header), with flags `0x01` data, `0x02` primary switch announcement and `0x08` sync.
  It receives (`0x1800D6600`) the same five bytes and, with flag `0x80`, a u8 length followed by that many bytes, which it skips, so it reads the V3 header; it delivers nothing with flag `0x04`.
- V2 checks no other flag bit, and records each packet's counter, and with flag `0x08` its sync counter, before it looks at flag `0x04`.
  A SYN sent without a header starts with `0xFF`, so a V2 host reads it as a header with every flag set and drops it as carrying no data, after recording counter `0xFFFF`; only sync packets, which a single link does not send, are compared with the sync counter.

A host therefore puts no header in front of its packets unless its AVD configuration selects SMILES V2 for the connection, which the client cannot tell from the request.
The Windows App client's copy of the library has only V3 and `SmilesDisabled`.

Raw UDP and the rate controller:

- `rdpbase.dll` `CRdpUdpStream::InitializeInstance` (`0x180114450`) calls `CreateRdpUdpStreamWrapper` with version 11 and passes 7 as the flag byte offset, the index of the `0x01` byte in `htons(1)` stored at offset 6 of a zeroed 8-byte value.
- `CRdpUdpStreamWrapper::Initialize` (`0x180205A00`) puts the URCP rate controller host, as server, over `RdpUdpTransportAdapter` (constructor `0x180202A18`), with `SkipInitialHandshake`, raw queue mode, `BandwidthFloor` 256 and an MTU of the largest UDP MTU minus 136.
- The adapter frames packets as the [raw UDP filter](#raw-udp-filter) does, but its payload type table stops at 104: index 9 is 0, so it has no payload type 106.

The SYN, before the stream exists:

- `IceWrapperImpl::OnDataReceived` (`0x180254850`) hands packets to `rdpbase.dll` until `RegisterShortCut` (`0x180257510`) gives SMILES to the adapter.
- `CRdpUdpLocalEndpoint::CompleteNetworkRead` (`0x18006E270`) logs a zero correlation ID ("UDP SYN with NULL correlationId") and goes on; it ignores a SYN with the correlation ID flag that is shorter than 48 bytes.
- `CRdpUdpConnection::GetSynExData` (`0x18013D4C0`) reads `cookieHash` as eight big-endian u32s, and `CRdpUdpConnection::OnDataReceived` (`0x18006EDC8`) drops a SYN whose hash matches no registered request ("UDP connection cookieHash mismatch").
- `CreateHashFromMTCookie` (`0x180127EB8`) computes that hash as the SHA-256 of the request's 16-byte cookie, which is how `raw_udp::cookie_hash_property` and `raw_udp::cookie_hash_from_property` build it.

Keepalive and close, both payload type 104, which the adapter logs as `URCPDummyPacket`:

- `KeepAliveTimerCallback` (`0x180206AB4`) sends four zero bytes every 4000 ms.
- `OnDataReceived` (`0x180207460`) re-arms a timer on every packet, and `TimerCallback` (`0x1802090C0`) closes the stream after 16500 ms without one.
- `SendADummyPacket` (`0x180208B98`) sends a close step as eight zero bytes followed by the step: 1 FIN, 2 FIN-ACK, 3 ACK-FIN-ACK.
- A received packet whose last byte is not zero goes to `OnFinPacketReceived` (`0x180207A18`).
  A FIN is answered with a FIN-ACK and closes the stream after ten round-trip times; a FIN-ACK is answered with an ACK-FIN-ACK and completes the close; an ACK-FIN-ACK closes a stream whose close the peer started.

The Windows App client's [FIN packets](#fin-packets) are payload type 106, which the host has no index for, and the client logs payload type 104 without acting on it.
`ironrdp_rdpnano::side_connection` sends the host's keepalive and its FIN on close, answers its close steps, and with `SmilesFraming::Detect` sends its SYN without a header first, then alternately with and without one, and keeps the framing of the host's SYN+ACK.
Like the host, it drops a SYN carrying another cookie hash.
It also drops, instead of failing, a packet it cannot parse, a handshake packet other than the one it waits for, and a payload type 104 packet received before the handshake completed; with the header framing, it drops a handshake packet sent without one before SMILES reads it.
The raw UDP filter of the host was not traced for these cases.

### Direct mode on the host

Only parts were seen.
Type 33 hands `SC_OnCapsConfirmed` a source descriptor of the u16 at offset 8 bytes from offset 12, followed by combined capabilities of the u16 at offset 10 bytes.
`WDConnectDD` checks the support of types 34 and 35, and a log string reads "Sending Demand Active PDU over ConnectionControl".
The sequence itself was not traced.

### Not recovered on the host

- Whether production session hosts run a newer `rdpnanoTransport.dll`, with SMILES V3, and what share of connections their AVD configuration gives SMILES V2.
- Whether a production host gets feature bit 1, and so negotiates 35 rather than 24.
- When the Windows App client sends its capabilities relative to the end of licensing, which decides between the `CONCTRL` and MS-RDPBCGR requests.
