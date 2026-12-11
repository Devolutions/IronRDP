# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/ironrdp-assistance-v0.1.0)] - 2026-12-11

### <!-- 1 -->Features

- Add ironrdp-assistance for Remote Assistance ([#2688](https://github.com/Devolutions/IronRDP/issues/2688)) ([62c4753149](https://github.com/Devolutions/IronRDP/commit/62c47531492be8d84f93ab57fe57bc0bf8ae5b35)) 

  Adds `ironrdp-assistance`, one crate for what Windows Remote Assistance
  needs on top of the core protocol.
  
  - `remdesk`: session initialization over the `remdesk` static virtual
  channel, as described in [MS-RA], with expert (client) and novice
  (server) processors.
  The novice side has a handler judge the expert's credentials and report
  outcomes.
  - `encomsp`: the Multiparty Virtual Channel Extension, as described in
  [MS-RDPEMC], which Remote Assistance uses to hand over control.
  It has codecs for every order, decoding of several orders packed into
  one channel message, and client and server processors.
  - `invitation`: parsing of `.msrcincident` invitations and connection
  strings, LHTICKET decryption, and PassStub encryption and decryption, as
  described in [MS-RAI] and following FreeRDP.
  
  The crate is `no_std` and performs no I/O: invitation text and passwords
  come from the caller.
  Nothing in the client uses it yet.
  The chat (`70`), share control (`71`) and file transfer channels, and v3
  tokens, are not implemented; the README says so.
  
  Tests live in `ironrdp-testsuite-core` under `tests/assistance/`, and
  the `remdesk_decode` and `encomsp_decode` fuzz targets cover the
  decoders and processors.


