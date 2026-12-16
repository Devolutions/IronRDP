# IronRDP Standard RDP Security

`ironrdp-rdpsec` protects legacy RDP client traffic with 40-, 56- or 128-bit RC4 as specified in [MS-RDPBCGR] section 5.3.
Prefer TLS or CredSSP: Standard RDP Security does not authenticate the server and can negotiate no encryption.
The encrypted path accepts proprietary RSA certificates, not X.509 chains or FIPS encryption.

`Config::enable_standard_rdp_security` alone permits only unencrypted Standard RDP Security.
To also offer RC4, disable TLS and CredSSP, enable Standard RDP Security and call `ClientConnector::with_rc4_encryption()` before negotiation.
Read `result.rdp_security()` before moving fields out of the connection result and pass it to `ActiveStageBuilder::build_with_rdp_security` instead of calling `build()`.
Use the connection's activation factory for reactivation.
Cloning `SharedSecurity` shares the same packet counters and cipher streams.
Send protected frames exactly once in the order they were encoded, and close the connection on authentication failure.

[MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
