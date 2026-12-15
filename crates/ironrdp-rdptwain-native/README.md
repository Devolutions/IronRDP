# ironrdp-rdptwain-native

`ironrdp-rdptwain-native` runs the TWAIN requests of the `ironrdp-rdptwain` channel on a local scanner.
`create_handler` returns the `TwainHandler` of one channel, which runs requests in order on a worker thread and sends each response through a callback, so a request that waits for the user does not hold the session loop.
Requests waiting for the worker thread are bounded in number and size; past the bound, a request fails at once with `TWRC_FAILURE`.
Dropping the handler stops the worker thread once the request it runs, if any, returns.

On Windows, requests run through the 64-bit TWAIN 2 data source manager, `TWAINDSM.dll`, loaded from System32 into the client process.
It redirects the scanner named in the configuration, or the default source, and follows the rules of the Windows client's proxy that `PROTOCOL.md` in `ironrdp-rdptwain` describes, including native, memory and file transfers.
A 64-bit process cannot load 32-bit TWAIN drivers, so scanners that only have those are not reachable.

Without the data source manager, and on other platforms, where TWAIN data source managers are rare, every request fails with `TWRC_FAILURE` and zeroed data, as the Windows client answers when it cannot load one.

The platform-independent parts of the Windows backend (the conversions between wire and in-memory TWAIN structures, the file transfer rules, and the bound on waiting requests) are internal; the `__test` feature exposes them to the test suite only.
