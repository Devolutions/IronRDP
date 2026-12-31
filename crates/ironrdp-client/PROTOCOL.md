# Client behavior taken from Windows App

This note records connection behavior that `ironrdp-client` takes from Windows App 2.0.1747.0 (`rdclientax.dll`, image base `0x180000000`) where the specifications leave it to the client, so that the `oracle: reference` markers in the tests have one place to point to.
Function names come from the client's symbols and trace strings; addresses are those of that build.

## Overall connection timeout

Windows App bounds each connection with one timer, the core's overall connection timer, from the moment its transport connects until the connection is up.

### Duration

The function that arms the timer (`0x180378E90`) reads the core property `ConnectionTimeout`, starting from 900 seconds, logs `Overall connection timeout %d seconds` and arms a timer of that many seconds times 1000 milliseconds.

- The core property table (entry at `0x180C16CA0`, in the table that starts at `0x180C15D60`) also gives `ConnectionTimeout` the default 900.
- The same entry attaches a range validator (`CTSRangeValidator`, built in `0x1806AFC00`, check at `0x1806B34D0`) that accepts 0 through 600, so a value set through the property set cannot exceed 600 seconds although the default does.
- The only writer of the property in `rdclientax.dll` is the ActiveX property setter `0x1801167E0`, which sits with its getter `0x1801168A0` between the `ShutdownTimeout` and `SingleConnectionTimeout` pairs, the place of `overallConnectionTimeout` in `IMsRdpClientAdvancedSettings`.
- No `.rdp` file property and no registry value sets it: the string `ConnectionTimeout` (`0x180A07798`) is referenced only by the property table, that getter and setter, and the arming function.

Whether the Windows App host calls that setter was not checked; unless it does, its connections use 900 seconds.
All of this was read from the binary and not observed on a running client.

### Span

The core's protocol handler arms the timer in its `OnTransportConnected` handler (`0x1803917E0`, slot 24 of the vtable at `0x180A6C290`).
`CTSProtocolHandlerBase::OnTransportConnected` (`0x1803A1170`) passes that notification up through each protocol layer unchanged, from the transport stack that calls it (`0x1807941F0`).
That stack is read as `MTTransportStack` (`0x180792600`), which resolves the server name, reads the gateway usage method and arms a connection timer from `SingleConnectionTimeout` (60 seconds), so the timer starts once the TCP connection, or the RD Gateway tunnel, is connected.
Name resolution and the TCP connect attempts run before it, under `SingleConnectionTimeout`.

Everything after the transport connects runs under the timer: the X.224 negotiation, TLS, CredSSP, the MCS connection, licensing, the capabilities exchange and the client's finalization PDUs.

The core state machine (`0x180371F80`, table at `0x1809C6280`) cancels the timer (`0x180379550`) in its action `CC_ACT_ON_SHARE_CREATED`, at `0x18037266E`.
That action follows `CC_ACT_SEND_REQUEST_CONTROL_PDU`: after the Confirm Active, the client reaches it once it has sent the Synchronize, Control Cooperate and Control Request Control PDUs, each send posting the event that moves the state machine on (`0x180377504`).
The timer does not wait for the server's finalization PDUs or for the first graphics update.

The timer is also cancelled when the transport disconnects (`0x18034B740`), and the arming function removes a pending timer before it arms a new one, so each connection, including a redirection target or a reconnection, gets the full duration again.

### Expiry

When the timer fires, `CTSConnectionHandler::AsyncOnProtocolTimerFiredWorker` (`0x180358510`) checks that the timer is still armed, logs `Protocol exchange timer fired. Disconnecting!`, sets the disconnect reason to 264 (`0x108`) and posts core event 6, which starts the disconnection (`CC_ACT_START_DISCONNECTION`).
264 is the ActiveX disconnect reason for a connection that timed out.
If the timer cannot be armed, the arming function disconnects with reason 1544 (`0x608`), the internal timer error.

### In IronRDP

`ironrdp-client` bounds the part of each connection after its transport connects the same way, with `ConfigBuilder::with_connection_timeout` and a default of 900 seconds; like Windows App, it reads no `.rdp` property for it.

- The timeout starts once the transport is connected: the TCP connection, the RD Gateway tunnel, the AVD DirectStream data channel, the Nano bridge or the RDCleanPath WebSocket.
- What comes before is not bounded the same way.
  Windows App bounds name resolution, the TCP connect attempts and the gateway setup with `SingleConnectionTimeout`, 60 seconds.
  IronRDP bounds only each direct TCP connect attempt, and only when `ConfigBuilder::with_tcp_connect_attempt_timeout` sets a limit; by default, name resolution, TCP connects, the setup of an AVD gateway connection and the RDCleanPath WebSocket handshake have none.
  The setup of an RD Gateway tunnel over HTTP or RPC over HTTP gets the same 60 seconds as in Windows App.
- It ends when the connection sequence completes, which in IronRDP is after the server's Font Map PDU, slightly later than Windows App's cancellation.
- Each transport's connection sequence runs under a timer of its own, so a connection that times out on one transport fails like any other failure there.
  Where the client falls back to another transport, such as the Nano bridge falling back to TCP or a direct attempt falling back to the gateway, the next transport gets the full timeout again once it connects.
- When it elapses, the connection fails with a `connection timeout` error that names the step still running: the RD Gateway setup, the AVD DirectStream graphics setup, the X.224 negotiation, the TLS upgrade, Microsoft Entra authentication, the RDCleanPath handshake, or CredSSP and the connection finalization, which IronRDP runs as one step.
  Its source is an `rdp::ConnectionTimeout` whose `disconnect_reason` is 264, the reason Windows App reports when its overall connection timer fires.
  The RD Gateway setup reports 264 as well, as the ActiveX reason for a connection that timed out; which reason Windows App reports when `SingleConnectionTimeout` runs out was not traced.
  Only an embedder that reads the error's source gets that reason: `ironrdp-activex` reports a connection error of this kind with reason 0, and reports 264 only when its own overall connection timer fires.
