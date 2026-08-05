# IronRDP RDCleanPath

RDCleanPath PDU structure used by IronRDP and Devolutions Gateway.

This crate is part of the [IronRDP] project.

RDCleanPath version 1 carries the client X.224 request so the proxy can perform X.224 followed by TLS.
Version 2 is a strict wire-format superset that adds an opaque server preconnection PDU.
For version 2, the proxy forwards that PDU unchanged, performs TLS immediately, and leaves CredSSP and X.224 to the client over the established stream.

Both wire versions decode into the semantic `RDCleanPath` message model. Classic request and response
variants imply version 1; PCB-front variants imply version 2. Decoding rejects a wire version whose
body has the other version's shape.

[IronRDP]: https://github.com/Devolutions/IronRDP
