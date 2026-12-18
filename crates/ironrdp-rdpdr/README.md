# IronRDP RDPDR

Implements the RDPDR static virtual channel as described in
[\[MS-RDPEFS\]: Remote Desktop Protocol: File System Virtual Channel Extension][spec]

[spec]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/34d9de58-b2b5-40b6-b970-f82d4603bdb5

The same processor also runs on the `RDPDR` dynamic virtual channel through `ironrdp_dvc::SvcOverDvc`; [PROTOCOL.md](PROTOCOL.md) describes that channel.

This crate is part of the [IronRDP] project.

## Virtual Printers

`Rdpdr::with_printer` announces a PostScript virtual printer using
`MS Publisher Imagesetter` as the default server-side driver. This matches
FreeRDP's default CUPS printer driver for PostScript redirection and keeps the
client format-agnostic: printer IRPs deliver the raw job bytes to the backend.
Printer devices are advertised after the server sends `RDPDR_USER_LOGGEDON_PDU`;
pre-logon announces remain reserved for special devices such as smart cards.

Use `Rdpdr::with_printer_driver` when the target host needs a different
installed printer driver. The selected driver controls the document format the
server writes to the redirected printer, so consumers are responsible for any
PostScript-to-PDF or other conversion step before presenting the job to a user.

`Rdpdr::with_redirected_printer` announces an `RdpdrPrinter` with its own flags and cached configuration.
Call it once per printer: each one gets its own `PRN<n>` port name, and only the first printer marked default keeps the default flag, as MS-RDPEPC 2.2.2.1 requires.

## Printer Cache Data

Windows servers send `PAKID_PRN_CACHE_DATA` when a user changes printing preferences, installs a queue on the redirected port, or renames or deletes a redirected queue (MS-RDPEPC 3.2.5.1.3 to 3.2.5.1.6).
`Rdpdr::with_printer_cache_store` saves these through an embedder-supplied `RdpdrPrinterCacheStore` and sends the saved data back as `CachedPrinterConfigData` in the next announcement.
A driver saved from an add event replaces the announced driver unless the printer was created with `with_explicit_driver(true)`.
Cached configuration is driver-specific (MS-RDPEPC 3.1.1.1), so each entry records the driver it was produced for, and it is not sent with another driver.
The channel does no I/O itself: `InMemoryRdpdrPrinterCacheStore` keeps entries for the process lifetime, and `ironrdp-rdpdr-native` provides a file-backed store.
Store errors, oversized blobs (over 256 KiB), and messages for printers this client did not announce are logged and ignored; a malformed message fails the channel, as other malformed RDPDR packets do (MS-RDPEFS 3.1.5.2).
Entries are keyed by the local queue name and record the name the server gave the printer, from a rename event or a queue installed on the redirected port, so the next announcement uses that name (MS-RDPEPC 3.2.5.1.3, 3.2.5.1.6).
The redirected printer is renamed, not the local Windows queue: a server must not rename printers on the client machine.

`PAKID_PRN_USING_XPS` for a printer announced with `RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT` reaches `RdpdrBackend::handle_printer_using_xps`; one for a printer announced without the flag is logged and ignored (MS-RDPEPC 3.2.5.1.2).

## Printers on the Server

`RdpdrServer` receives the printers a client redirects and prints to them.
A backend opts in by adding the printer set in `RdpdrServerBackend::capabilities`, and the default advertises the drive set only, as before.
IronRDP's own client announces no printer to a server that doesn't advertise the printer set.
mstsc, Windows App and FreeRDP announce theirs whatever the server advertised, so a backend that doesn't take printers refuses them in `on_device_announce`.

```rust,ignore
fn capabilities(&self) -> Capabilities {
    let mut capabilities = Capabilities::new();
    capabilities.add_drive();
    capabilities.add_printer();
    capabilities
}
```

`DeviceAnnounceHeader::printer_announce` decodes the announce of a `DeviceType::Print` device into a `PrinterAnnounce`: the flags, the client's driver and printer names, and the cached configuration the client kept from an earlier session (MS-RDPEPC 2.2.2.1).
The Unicode names are `UnframedString`s that keep the UTF-16 units the client sent, as the printer cache messages do, so `to_native` converts one strictly and an unpaired unit is never replaced behind the backend's back.
A printer whose announce data is malformed is answered with `STATUS_INVALID_PARAMETER` and never reaches `on_device_announce`; the rest of the announce, and the channel, go on.
MS-RDPEFS 3.1.5.2 says a malformed packet SHOULD end the channel, and this departs from it on purpose, because the announce framing is intact and only that one device is affected.
Applying the cached configuration to the queue the backend creates is the backend's job (MS-RDPEPC 3.3.5.1.1).

A print job uses the existing `RdpdrServer::drive_create`, `drive_write` and `drive_close`, or the matching `RdpdrServerMessage` variants, on the printer's device id:

1. `drive_create` opens the job.
   The request carries no path, as MS-RDPEPC 2.2.2.7 requires, so its path and access arguments are ignored.
   A printer's response is the completion header and `FileId` alone (MS-RDPEPC 2.2.2.10), so the server reads `Information` only when it's there and takes it as 0 otherwise, whatever the status.
   For any other device the decoder reads a missing `Information` as 0 only when the status is `STATUS_SUCCESS`, the one case MS-RDPEFS 2.2.1.5.1 says may be skipped.
2. `drive_write` sends the job's data once the create response arrived with `STATUS_SUCCESS`, using the `FileId` in that response, and only when the previous write has been answered (MS-RDPEPC 3.3.5.1.9 and MS-RDPEFS 3.3.5.2.9, which asks for the wait only without `ENABLE_ASYNCIO`; the server always waits).
   `on_write_complete` reports how much of a write the client took, and the backend sends the remainder as the next write.
3. `drive_close` ends the job.

Each of these fails without sending anything when the job isn't in the state the next request needs.

A printer announced with `RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT` can take XPS jobs.
`RdpdrServerBackend::use_xps` is asked once for such a printer, and when it says yes the server sends `PAKID_PRN_USING_XPS` ahead of the first write of every job on that printer (MS-RDPEPC 3.3.5.1.2); the data the backend writes must then be an XPS document.

`RdpdrServer` sends no printer cache messages (`PAKID_PRN_CACHE_DATA`, MS-RDPEPC 3.3.5.1.3 to 3.3.5.1.6).
They report changes a user makes to the redirected queue on the server, which only the embedder can see, so a client that gets none keeps no configuration for the next session.

[IronRDP]: https://github.com/Devolutions/IronRDP
