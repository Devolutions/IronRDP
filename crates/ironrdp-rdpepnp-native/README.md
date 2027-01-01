# IronRDP RDPEPNP native backend

Plug and Play device backend for the [MS-RDPEPNP] client in `ironrdp-rdpepnp`: media players and phones (MTP) and
cameras (PTP) of this computer, which the remote computer opens as files.

- `local_devices` lists the present devices that have the interface of Windows Portable Devices or that of still image
  devices, with their instance ID and name.
- `NativePnpDevices::new` takes the instance IDs to redirect and returns the device descriptions to announce and a
  factory of `PnpBackend`s, or `None` when none of the devices is present.
  The backend opens the device interface with `CreateFileW` and runs every read, write and I/O control as overlapped
  I/O on a thread of its own, so a request that waits does not block the others; a cancel from the server cancels it
  with `CancelIoEx`. A read or an I/O control asks for at most 16 MiB.

Only Windows has such devices: elsewhere `local_devices` returns an empty list and `NativePnpDevices::new` returns
`None`.

`ironrdp-client` wires this up behind its `pnp` feature with `PnpConfig::native`.

[MS-RDPEPNP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepnp/
