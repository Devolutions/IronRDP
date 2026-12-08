#![cfg(windows)]

//! The Easy Print handlers' checks that need no printer: DEVMODE bounds, the driver namespace of a print capabilities
//! document, and printers the client did not announce.

use std::sync::Arc;

use ironrdp_core as _;
use ironrdp_pdu as _;
use ironrdp_rdpdr as _;
use ironrdp_rdpdr_native::easy_print::{
    EasyPrintPrinters, WindowsPrintTicketHandler, WindowsPrinterDriverHandler, device_namespace, devmode_len,
};
use ironrdp_rdpexps::driver::PrinterDriverHandler as _;
use ironrdp_rdpexps::ticket::PrintTicketHandler as _;
use ironrdp_svc as _;
use tracing as _;
use windows as _;

/// `HRESULT_FROM_WIN32(ERROR_INVALID_PRINTER_NAME)`.
const E_INVALID_PRINTER_NAME: u32 = 0x8007_0709;

/// Returns a DEVMODEW header claiming `dm_size` and `dm_driver_extra`, padded to `len` bytes.
fn devmode(dm_size: u16, dm_driver_extra: u16, len: usize) -> Vec<u8> {
    let mut devmode = vec![0u8; len.max(72)];
    devmode[68..70].copy_from_slice(&dm_size.to_le_bytes()); // dmSize, after dmDeviceName and the versions
    devmode[70..72].copy_from_slice(&dm_driver_extra.to_le_bytes()); // dmDriverExtra
    devmode.truncate(len);
    devmode
}

// oracle: Win32 DEVMODEW documentation, where the structure spans dmSize bytes followed by dmDriverExtra private bytes
#[test]
fn devmode_length_is_its_size_and_driver_extra_when_present() {
    assert_eq!(devmode_len(&devmode(220, 16, 300)), Some(236));
    // Claims more than it carries.
    assert_eq!(devmode_len(&devmode(220, 16, 235)), None);
    // Too small to hold dmFields.
    assert_eq!(devmode_len(&devmode(74, 0, 100)), None);
    // Cut before dmFields.
    assert_eq!(devmode_len(&devmode(220, 0, 70)), None);
}

// oracle: Print Schema specification, where print capabilities declare the Print Schema namespaces and the driver's own
#[test]
fn device_namespace_is_the_first_namespace_outside_the_print_schema() {
    let document = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Print capabilities -->
<psf:PrintCapabilities xmlns:psf="http://schemas.microsoft.com/windows/2003/08/printing/printschemaframework"
    xmlns:psk="http://schemas.microsoft.com/windows/2003/08/printing/printschemakeywords"
    xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:ns0000='http://www.contoso.com/printschema/2005'
    version="1"><psf:Feature name="ns0000:Stapling"/></psf:PrintCapabilities>"#;
    let utf16: Vec<u8> = [0xFF, 0xFE]
        .into_iter()
        .chain(document.encode_utf16().flat_map(u16::to_le_bytes))
        .collect();

    let expected = Some("http://www.contoso.com/printschema/2005".to_owned());
    assert_eq!(device_namespace(document.as_bytes()), expected);
    assert_eq!(device_namespace(&utf16), expected);
}

#[test]
fn device_namespace_is_absent_from_a_print_schema_only_document() {
    let document = br#"<psf:PrintCapabilities xmlns:psf="http://schemas.microsoft.com/windows/2003/08/printing/printschemaframework" version="1"/>"#;

    assert_eq!(device_namespace(document), None);
}

// The ClientPrinterId of MS-RDPEXPS is the DeviceId of an announced printer; any other ID has no local queue.
#[test]
fn printer_the_client_did_not_announce_is_refused() {
    let printers = EasyPrintPrinters::new();
    printers.set([(7, "Office".to_owned())]);
    let mut ticket = WindowsPrintTicketHandler::new(printers.clone()).expect("start the print ticket worker");
    let mut driver = WindowsPrinterDriverHandler::new(printers, Arc::new(|_, _| panic!("no dialog opens")));

    assert_eq!(ticket.bind_printer(8, 1).result, E_INVALID_PRINTER_NAME);
    assert_eq!(driver.initialize_printer(8), E_INVALID_PRINTER_NAME);
}
