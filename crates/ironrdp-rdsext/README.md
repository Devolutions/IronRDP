# ironrdp-rdsext

`ironrdp-rdsext` implements the client side of five dynamic virtual channels that Windows sessions open and that no Microsoft Open Specification documents:

- `Microsoft::Windows::RDS::NamedPipe` shares named pipes hosted on the client machine with session processes; Windows App carries cross-machine UI Automation over it.
- `Microsoft::Windows::RDS::Notify` tells the session that keyboard focus moved from the session to the client's own controls.
- `Microsoft::Windows::RDS::MonitorConfiguration` describes the client's physical monitors (identity, modes, scale, physical size, EDID, HDR), complementing the MS-RDPEDISP display control channel, which only resizes the session layout.
- `Microsoft::Windows::RDS::ShellExecuteRedirection` lets a session host open a URI on the client, such as a link clicked in a RemoteApp, subject to the client's allow-list.
- `Microsoft::Windows::RDS::RemoteAppAuxRedirection` accompanies RemoteApp graphics redirection and lets the session host raise the priority of desktop composition on the client.

`PROTOCOL.md`, next to this README in the repository, describes the layouts, the client behavior, and the fields whose meaning is not known.
It follows the Windows App 2.0.1747.0 client, except for auxiliary redirection, which Windows App does not implement and which follows the Windows 11 Remote Desktop client (`mstscax.dll`).

Each module provides the PDU codecs and a `DvcProcessor`.
The crate performs no I/O: it opens no local pipe or URI, watches no keyboard shortcut, enumerates no monitor, and changes no scheduling priority.
The integrating client moves pipe messages, triggers the notification, supplies monitor records, decides whether a URI is allowed and opens it, and applies composition priority changes through handler traits and methods, and delivers the returned channel messages through its session transport.
