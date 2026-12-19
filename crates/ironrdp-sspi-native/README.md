# IronRDP Windows SSPI

Windows SSPI security packages for IronRDP clients, in place of the sspi crate's own implementations.

Windows provides NTLM and Kerberos and locates the KDC itself, ignoring KDC URLs, KDC proxy settings and IAKerb.
Smart cards require a minidriver that publishes the certificate in the user's personal store.
Use the `sspi` crate for emulated smart cards, in-memory private keys or Remote Credential Guard.

- `WindowsSspi` implements `CredsspSecurityProvider`.
  Pass it to `ClientConnector::with_credssp_security_provider` so that the connection's CredSSP exchange authenticates through Windows.
- `ClientContext` is the client side of one SSPI security context, for protocols that carry SSPI tokens themselves, such as the RD Gateway's HTTP and RPC authentication.
  Windows does not know the connection that carries the tokens, so pass a TLS channel binding to `ClientContext::set_channel_binding` when the server requires one.

The client serializes SSPI handshake steps for the same identity because concurrent NTLM handshakes with the same credentials can fail on Windows.
It releases the lock between steps while the peer responds.

The crate is empty on other platforms.

This crate is part of the [IronRDP] project.

[IronRDP]: https://github.com/Devolutions/IronRDP
