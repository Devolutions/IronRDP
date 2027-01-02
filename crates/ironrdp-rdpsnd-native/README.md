# IronRDP native audio backends

Native audio backends used by IronRDP clients, built on [CPAL].

## Features

- **Playback (default path)**: `cpal::RdpsndBackend` implements the RDPSND client handler for the
  static and dynamic audio output channels ([MS-RDPEA]).
  It decodes PCM, G.711, IMA and Microsoft ADPCM, GSM 6.10, Opus (`opus` feature) and, on Windows, AAC through
  Media Foundation (`aac` feature), and plays through a jitter buffer with a configurable latency target.
  It reports the buffered and device latency for Wave Confirm timing, and follows the system default device unless a device is selected.
  On Windows, `VolumeMode::Session` (the default) applies server volume to the application's WASAPI audio session, while `VolumeMode::Software` scales samples per stream so concurrent sessions in one process do not affect each other's volume.
  `PlaybackControl` provides lock-free local mute and gain control.
- **`capture`**: `RdpeaiCaptureBackend` implements the MS-RDPEAI `RdpeaiCaptureHandler` for the
  `AUDIO_INPUT` dynamic channel. It tries the requested recording layout first, then the
  selected microphone’s native layout. The backend converts samples to the negotiated
  rate and channel count before encoding PCM, G.711 or ADPCM. A format switch keeps the
  device open. Conversion supports 1–8 interleaved channels and 4–192 kHz. Multichannel
  audio keeps its lane order. Mono output uses the average of the input channels.
- **`endpoints`**: the local endpoints of audio endpoint redirection ([`ironrdp-rdpaudio`](../ironrdp-rdpaudio)):
  the playback and capture device lists the server sees, and backends that switch to the device the server selects.

`list_devices` enumerates the output and input devices; `DeviceSelector` picks one by ID or name.

When an active device disconnects, the backend tries to reopen it immediately.
It retries at short intervals for the first two seconds and then once a second while the device is unavailable.
An initial capture failure still reports the failure to the server.

The capture backend lives behind a feature flag so playback-only consumers do not
depend on the AUDIO_INPUT protocol crate.

This crate is part of the [IronRDP] project.

[CPAL]: https://github.com/rustaudio/cpal
[IronRDP]: https://github.com/Devolutions/IronRDP
[MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/
