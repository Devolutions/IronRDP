# IronRDP SRTP

SRTP and SRTCP packet protection ([RFC 3711]) for the media transports Azure Virtual Desktop can select, DirectStream ([`ironrdp-directstream`](../ironrdp-directstream)) and the Nano stack ([`ironrdp-rdpnano`](../ironrdp-rdpnano)), so both use one implementation of the rollover counter, the replay window and the source bookkeeping.

It implements three protection profiles:

- `SRTP_AES128_CM_HMAC_SHA1_80` ([RFC 3711]);
- `SRTP_AEAD_AES_128_GCM` and `SRTP_AEAD_AES_256_GCM` ([RFC 7714]).

`SrtpSender`, `SrtpReceiver`, `SrtcpSender` and `SrtcpReceiver` are keyed from DTLS-SRTP keying material ([RFC 5764]), from a master key and master salt, or from session keys.
A receiver tracks the rollover counter and a 64-packet replay window of each source, for at most `MAX_STREAMS` sources, and only a packet that authenticates admits a source or moves its state.
`SrtpPacketCipher` is the packet transform alone, for transports that number their packets their own way: the caller gives the packet index, the SSRC of the IV, where encryption starts and the rollover counter the HMAC-SHA1 tag authenticates.

The crate performs no I/O and is `no_std` with `alloc`.

[RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711
[RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764
[RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714
