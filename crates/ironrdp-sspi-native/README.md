# IronRDP Windows SSPI

Windows SSPI security packages for IronRDP clients, in place of the sspi crate's own implementations.

Authenticating through the operating system uses the NTLM and Kerberos implementations Windows maintains, finds the KDC the way Windows does, and lets a smart card authenticate through its minidriver.

- `WindowsSspi` implements `CredsspSecurityProvider`.
  Pass it to `ClientConnector::with_credssp_security_provider` so that the connection's CredSSP exchange authenticates through Windows.
- `ClientContext` is the client side of one SSPI security context, for protocols that carry SSPI tokens themselves, such as the RD Gateway's HTTP and RPC authentication.

Handshakes that supply the same credentials take turns, because Windows fails concurrent NTLM handshakes with the same credentials.

The crate is empty on other platforms.

This crate is part of the [IronRDP] project.

[IronRDP]: https://github.com/Devolutions/IronRDP
