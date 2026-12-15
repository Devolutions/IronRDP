#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]

extern crate alloc;

pub mod driver;
pub mod pdu;
pub mod ticket;

/// Name of the dynamic channel that carries the Printer Ticket Interface.
pub const TICKET_CHANNEL_NAME: &str = "TSVCTKT";
/// Name of the dynamic channel that carries the Printer Driver Interface.
pub const DRIVER_CHANNEL_NAME: &str = "XPSRD";

/// Largest reassembled message the processors accept, 16 MiB.
///
/// The specification sets no limit. Print tickets, DEVMODEs and capability requests are far smaller, and the dynamic
/// channel drops a larger message before reassembling it.
pub const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

/// HRESULT of a successful call.
pub const S_OK: u32 = 0x0000_0000;
/// HRESULT of a call the client does not implement.
pub const E_NOTIMPL: u32 = 0x8000_4001;
/// HRESULT of a refused interface query.
pub const E_NOINTERFACE: u32 = 0x8000_4002;
/// HRESULT of an unspecified failure.
pub const E_FAIL: u32 = 0x8000_4005;
/// HRESULT of a call with an invalid argument.
pub const E_INVALIDARG: u32 = 0x8007_0057;
/// HRESULT of `ERROR_BUSY`, returned when a properties dialog of the same kind is already open.
pub const E_BUSY: u32 = 0x8007_00AA;
