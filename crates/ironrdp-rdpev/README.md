# IronRDP RDPEV

`ironrdp-rdpev` implements the client side of the Remote Desktop Protocol: Video Redirection Virtual Channel Extension ([MS-RDPEV]).

With this legacy multimedia redirection, also known as TSMF, a server that plays audio or video through Media Foundation or DirectShow sends the compressed samples to the client instead of the decoded frames.
The client plays them with its own media pipeline and places the video over the server's video window.

The server opens several dynamic channels named `TSMF`: one control channel per presentation and one channel per stream.
The channels share one `TsmfSession`, so a client registers a factory that creates a `TsmfClient` per channel:

```rust,ignore
let session = TsmfSession::new(Box::new(my_media_pipeline), ClientCapabilities::new(PlatformCapability::MF, AudioSupport::SUPPORTED));
drdynvc.attach_dynamic_channel_factory(CHANNEL_NAME, move || TsmfClient::new(session.clone()));
```

The crate provides the codecs for every message of the specification, including interface manipulation from [MS-RDPEXPS].
It answers capability exchanges, format checks, topology and shutdown requests itself, and keeps track of presentations, streams, and the channel of each stream.
A `MediaHandler` implemented by the embedder decides which formats it plays and receives the presentation lifecycle, samples, playback state, geometry, and volume changes.
The embedder reports played samples and client events through `TsmfSession`, which returns the messages to send on the right channel.

The crate performs no I/O, decodes no media, and renders nothing.
Malformed and out-of-sequence messages are logged and ignored, as the specification requires.
`PROTOCOL.md`, next to this README in the repository, records where the Windows App client confirms or departs from the specification.

[MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
[MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
