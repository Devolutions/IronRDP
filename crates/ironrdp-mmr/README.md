# IronRDP MMR

`ironrdp-mmr` implements the client side of the Azure Virtual Desktop multimedia redirection channel, `com.microsoft.rdc.dvc.mmr.1`.

A browser extension in the session redirects `<video>` and `<audio>` playback and WebRTC calls over this channel, so that the client decodes and renders the media and shows the video in an overlay above the remote desktop.

No Microsoft Open Specification documents this channel.
The message layouts and the client behavior follow the Windows App 2.0.1747.0 client.
`PROTOCOL.md`, next to this README in the repository, describes them.

The crate provides:

- the stream framing (`frame`): each message is preceded by its length as a varint;
- codecs for the channel's protobuf messages (`msg`), the Chromium media remoting RPCs and media frames (`remoting`), and the WebRTC redirection envelope (`webrtc`);
- `MmrClient`, a `DvcProcessor` that answers the handshake, renderer acquisition, stream initialization and flush requests itself, and hands everything else to an `MmrHandler`.

The crate performs no I/O and decodes no media.
The integrating client implements `MmrHandler`: it reports its capabilities, runs a local media pipeline fed with the frames the processor delivers, places the video overlay where the server asks, and answers through an `Outbox` or `MmrClient::send`.

Known limitations:

- WebRTC payload messages are passed through as raw bytes: their field names could not be recovered, so a client that redirects WebRTC calls must decode them itself.
- Encrypted media, double-hop redirection and trace collection are not implemented.
