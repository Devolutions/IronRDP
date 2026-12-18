# Device redirection over a dynamic virtual channel

No Microsoft Open Specification documents carrying the file system virtual channel extension ([MS-RDPEFS]) over a dynamic virtual channel.
This note describes the behavior IronRDP implements, following the Windows App 2.0.1747.0 client, so the `oracle: reference` markers in its tests have one place to point to.

## Channel

The dynamic virtual channel is named `RDPDR`, in upper case.

## Framing

Each DVC message carries exactly one device redirection PDU, from its `RDPDR_HEADER` to its last byte, with no `CHANNEL_PDU_HEADER`.
The DVC layer ([MS-RDPEDYC]) splits and reassembles messages, so the PDU bytes are those the `rdpdr` static channel delivers after [MS-RDPBCGR] 3.1.5.2.2.1 reassembly.

- Receiving: the client copies each DVC message and queues it to the same PDU dispatcher that serves the static channel, which reads `Component` and `PacketId` from the first 4 bytes.
  It rejects an empty message.
- Sending: the client's send path checks which transport is attached and writes each PDU either with `VirtualChannelWrite` on the static channel or as one DVC message.

The PDUs, capability exchange, and device I/O are those of [MS-RDPEFS] and its extensions; nothing about them changes on this channel.

## Selection

No capability or PDU announces the channel.
Windows App decides from the connection settings, through its `EnableRdpDrDVC` property:

- When the property is set, the client listens for `RDPDR` and does not load its `rdpdr` static channel, so `rdpdr` is absent from the client network data.
- Otherwise, the client uses the `rdpdr` static channel only.

The server then opens `RDPDR` and starts the [MS-RDPEFS] exchange on it with a server announce request.

## Closing

When the channel closes, the client detaches it and discards its device redirection session.
A channel the server opens later starts a new session.

[MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
[MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/
[MS-RDPEFS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/
