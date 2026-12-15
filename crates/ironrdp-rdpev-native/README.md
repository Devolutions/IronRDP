# IronRDP native media redirection pipeline

`ironrdp-rdpev-native` plays media redirected over TSMF video redirection ([MS-RDPEV], `ironrdp-rdpev`), whose
protocol crate performs no I/O: `tsmf_handler` returns a `MediaHandler` and the `TsmfPlayer` the session loop polls.

The handler drives a `MediaEngine`, which keeps a clock per presentation, decodes each stream on a worker thread of its own,
plays audio on the outputs it is given, and composes the due video pictures over the
desktop, scaled to the window the server reports and clipped to its visible region.
The client has no window of its own over the session, so the pictures reach the front end as regular graphics
updates, as video optimized remoting ([MS-RDPEVOR]) pictures do.

With the `audio` feature, `NativeAudioOutput` plays audio through the `ironrdp-rdpsnd-native` playback backend.
Without an audio output, the engine refuses audio streams.

Decoders come from a `DecoderBackend`.
On Windows, `MediaFoundationBackend` uses the Media Foundation decoder transforms installed on the computer, so the
formats offered to the server are the ones it can actually decode.
`platform_backend` returns no backend on other platforms; the handler then reports every format as unsupported and
the server keeps rendering the media itself.

[MS-RDPEV]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
[MS-RDPEVOR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpevor/
