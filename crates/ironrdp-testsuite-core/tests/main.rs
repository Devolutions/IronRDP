#![allow(unused_crate_dependencies)] // false positives because there is both a library and a binary
#![allow(clippy::panic, reason = "panic is acceptable in tests")]
#![allow(clippy::unwrap_used, reason = "unwrap is fine in tests")]
//! Integration Tests (IT)
//!
//! Integration tests are all contained in this single crate, and organized in modules.
//! This is to prevent `rustc` to re-link the library crates with each of the integration
//! tests (one for each *.rs file / test crate under the `tests/` folder).
//! Performance implication: https://github.com/rust-lang/cargo/pull/5022#issuecomment-364691154
//!
//! This is also good for execution performance.
//! Cargo will run all tests from a single binary in parallel, but
//! binaries themselves are run sequentially.

mod assistance;
mod bulk;
mod cfg;
mod clipboard;
mod connector;
mod cursor;
mod directstream;
mod displaycontrol;
mod dvc;
mod echo;
mod egfx;
mod error;
mod fuzz_regression;
mod gfxredir;
mod graphics;
mod input;
mod keyboard_layout;
mod mmr;
mod pcb;
mod pdu;
mod propertyset;
mod qoiz;
mod rail;
mod rail_dvc;
mod rdcleanpath;
mod rdpadrv;
mod rdpaudio;
mod rdpdr;
mod rdpeai;
mod rdpecam;
mod rdpeci;
mod rdpegt;
mod rdpei;
mod rdpel;
mod rdpemsc;
mod rdpemt;
mod rdpepnp;
mod rdpet;
mod rdpetxt;
mod rdpeudp;
mod rdpeusb;
mod rdpev;
mod rdpevor;
mod rdpewa;
mod rdpexps;
mod rdpnano;
mod rdpsec;
mod rdpsnd;
mod rdptwain;
mod rdsext;
mod server;
mod server_name;
mod server_session;
mod session;
mod srtp;
mod str_types;
mod svc;
mod svc_over_dvc;
mod teamsredir;
mod usb;
mod w365;
