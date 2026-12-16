# ironrdp-rdsext-native

`ironrdp-rdsext-native` gives the handlers of [`ironrdp-rdsext`](../ironrdp-rdsext) the local I/O and effects the Windows clients produce:

- `named_pipe::PipeBridge` connects each pipe a session process opens over `Microsoft::Windows::RDS::NamedPipe` to the local pipe server of the same name (`\\.\pipe\<name>`), with tokio's named pipe client, and moves messages both ways.
  It gives up on a pipe whose open result does not arrive within 20 seconds, as Windows App does.
  Other systems have no Windows named pipes, so the bridge closes each pipe the session connects to.
- `monitors` describes the client's monitors for `Microsoft::Windows::RDS::MonitorConfiguration`: it matches the monitor layout the client sends over display control with the monitors Windows reports through the display configuration API (supported modes, scale, physical size, SDR white level, EDID), and computes the incremental changes between two descriptions.
  Outside Windows, or for a layout monitor Windows does not report, the description comes from the layout alone.
- `shell_execute::UriAllowList` reproduces the allow-list that gates Windows App's ShellExecute redirection (`UriRedirection`, `UriAllowListState`, `UriAllowList`), and `shell_execute::ShellExecuteBackend` opens the URIs it covers with the operating system: `ShellExecuteW` on Windows, `open` on macOS, and `xdg-open` on other Unix systems.
  Launches run on their own threads, bounded like Windows App's queue, and each request is reported to a callback so a front end can show it or ask the user first.
- `mmcss::set_desktop_composition_mmcss` calls `DwmEnableMMCSS` as the Windows Remote Desktop client does for RemoteApp auxiliary redirection, and `mmcss::MmcssThread` registers a front end's presentation thread with the Multimedia Class Scheduler Service (`AvSetMmThreadCharacteristicsW`).
  Both report an unsupported operation on other systems.

The pipe bridge runs its I/O on the caller's tokio runtime and reports what the session must send as `PipeEvent`s, which the integrating client applies to the channel's processor in its session loop.
`PROTOCOL.md` in `ironrdp-rdsext` describes the client behavior this crate follows, and the documentation of `UriAllowList` states where its matching rules are IronRDP's own.
