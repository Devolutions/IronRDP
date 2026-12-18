# IronRDP Graphics Redirection

PDUs and client for the `Microsoft::Windows::RDS::RemoteAppGraphicsRedirection` dynamic virtual channel.

A server presents RemoteApp windows from buffers in shared memory pools instead of sending their pixels through the graphics pipeline.
WSLg's compositor uses it for the windows of Linux applications, with pools that the WSL virtual machine shares with the Windows host.

The channel has no published specification; the PDU layout follows FreeRDP's `gfxredir` channel, which WSLg's compositor uses.

`GfxRedirClient` performs no I/O.
An embedder supplies a `GfxRedirBackend` that maps the shared memory sections and shows the presented window content.
