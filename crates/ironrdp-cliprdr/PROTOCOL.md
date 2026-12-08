# Clipboard over a dynamic virtual channel

No Microsoft Open Specification documents carrying the clipboard virtual channel extension ([MS-RDPECLIP]) over a dynamic virtual channel.
This note describes the behavior IronRDP implements, following the Windows App 2.0.1747.0 client, so the `oracle: reference` markers in its tests have one place to point to.

## Channel

The dynamic virtual channel is named `CLIPRDR_DVC`.

## Framing

Each DVC message carries exactly one clipboard PDU, from its `CLIPRDR_HEADER` to its last byte, with no `CHANNEL_PDU_HEADER`.
The DVC layer ([MS-RDPEDYC]) splits and reassembles messages, so the PDU bytes are those the `cliprdr` static channel delivers after [MS-RDPBCGR] 3.1.5.2.2.1 reassembly.

- Receiving: the client hands each DVC message to the same clipboard engine that serves the static channel, as a single chunk marked first and last (`CHANNEL_EVENT_DATA_RECEIVED` with `CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST`).
  It ignores an empty message.
- Sending: the client writes each clipboard PDU as one DVC message.

The PDUs, capability exchange, and state machine are those of [MS-RDPECLIP]; nothing about them changes on this channel.

## Selection

No capability or PDU announces the channel.
Windows App decides from the connection settings, through its `EnableClipboardDVC` property:

- When the property is set, the client listens for `CLIPRDR_DVC` and does not load its `cliprdr` static channel, so `cliprdr` is absent from the client network data.
- Otherwise, the client uses the `cliprdr` static channel only.

The server then opens `CLIPRDR_DVC` and starts the [MS-RDPECLIP] exchange on it.

[MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
[MS-RDPECLIP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeclip/
[MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/
