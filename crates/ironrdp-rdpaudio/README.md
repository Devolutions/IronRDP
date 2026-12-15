# ironrdp-rdpaudio

`ironrdp-rdpaudio` implements the client side of audio endpoint redirection, which lets a server use several local playback and capture endpoints at once rather than the single devices of `AUDIO_PLAYBACK_DVC` and `AUDIO_INPUT`:

- `RDPAUDIO_DEVICE_ENUMERATOR` negotiates the redirected directions and lists the local endpoints.
- `RDPAUDIO_OUTPUT_DATA` carries one playback stream per channel, bound to a listed playback endpoint.
- `RDPAUDIO_INPUT_DATA` carries one capture stream per channel, bound to a listed capture endpoint.

No Microsoft Open Specification documents these channels.
The PDU layouts and the client behavior follow the Windows App 2.0.1747.0 client, and `PROTOCOL.md`, next to this README in the repository, describes them.
The data channels wrap the MS-RDPEA and MS-RDPEAI clients of `ironrdp-rdpsnd` and `ironrdp-rdpeai` and add the message that selects the endpoint.

An `AudioEndpointRedirection` holds the state the three channels share.
Create one per connection and register its enumerator processor once and a fresh data channel processor for every channel the server opens.

The crate performs no I/O: it lists no endpoint, plays nothing, and captures nothing.
The PDU codecs need only `alloc`; the channel processors and `AudioEndpointRedirection` need the default `std` feature.
The integrating client lists its endpoints through `AudioEndpointProvider`, plays and captures through `PlaybackEndpoint` and `CaptureEndpoint`, which extend the `ironrdp-rdpsnd` and `ironrdp-rdpeai` handler traits, and delivers the returned channel messages through its session transport.
