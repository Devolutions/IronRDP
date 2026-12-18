//! Server side of printer redirection: the printer announce decoder, the capability choice, and the printer rules for
//! the create, write and close requests of `RdpdrServer` ([MS-RDPEPC]).

use std::sync::{Arc, Mutex};

use ironrdp_core::{decode, encode_vec, impl_as_any};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    Capabilities, CapabilityMessage, ClientDeviceListAnnounce, ClientDriveLockControlResponse,
    ClientDriveNotifyChangeDirectoryResponse, ClientDriveQueryDirectoryResponse, ClientDriveQueryInformationResponse,
    ClientDriveQuerySecurityResponse, ClientDriveQueryVolumeInformationResponse, ClientDriveSetInformationResponse,
    ClientDriveSetSecurityResponse, ClientNameRequest, ClientNameRequestUnicodeFlag, CoreCapability,
    CoreCapabilityKind, CreateDisposition, CreateOptions, DesiredAccess, DeviceAnnounceHeader, DeviceCloseResponse,
    DeviceControlRequest, DeviceControlResponse, DeviceCreateRequest, DeviceCreateResponse, DeviceFlushBuffersResponse,
    DeviceIoRequest, DeviceIoResponse, DeviceReadResponse, DeviceType, DeviceWriteResponse, Devices, Information,
    MajorFunction, NtStatus, PrinterIoRequest, RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII,
    RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER, RDPDR_PRINTER_ANNOUNCE_FLAG_NETWORKPRINTER,
    RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT, ServerDeviceAnnounceResponse, ServerDriveIoRequest, VERSION_MINOR_RDP51,
    VersionAndIdPdu, VersionAndIdPduKind,
};
use ironrdp_rdpdr::pdu::epc::PrinterAnnounce;
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::server::{RdpdrServer, RdpdrServerBackend};
use ironrdp_rdpdr::{Rdpdr, RdpdrBackend, RdpdrPrinter};
use ironrdp_svc::{SvcMessage, SvcProcessor as _};

use super::{
    completion_id_of, duplicate_announce_reply, handshake_to_active, handshake_to_capability_exchange, ntstatus_at,
    read_u32,
};

/// Parses hexadecimal digits, two for each byte, whether the bytes are spaced as in the MS-RDPEPC protocol examples or
/// contiguous as in a capture.
fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// The Client Device List Announce Request of MS-RDPEPC 4.1.1: two printers and a parallel port.
fn spec_announce_example() -> Vec<u8> {
    hex("72 44 41 44 03 00 00 00 04 00 00 00 04 00 00 00
         50 52 4e 34 00 00 00 00 50 00 00 00 10 00 00 00
         00 00 00 00 00 00 00 00 1c 00 00 00 1c 00 00 00
         00 00 00 00 41 00 70 00 6f 00 6c 00 6c 00 6f 00
         20 00 50 00 2d 00 31 00 32 00 30 00 30 00 00 00
         41 00 70 00 6f 00 6c 00 6c 00 6f 00 20 00 50 00
         2d 00 31 00 32 00 30 00 30 00 00 00 04 00 00 00
         03 00 00 00 50 52 4e 33 00 00 00 00 74 00 00 00
         12 00 00 00 00 00 00 00 00 00 00 00 2e 00 00 00
         2e 00 00 00 00 00 00 00 43 00 61 00 6e 00 6f 00
         6e 00 20 00 42 00 75 00 62 00 62 00 6c 00 65 00
         2d 00 4a 00 65 00 74 00 20 00 42 00 4a 00 2d 00
         33 00 30 00 00 00 43 00 61 00 6e 00 6f 00 6e 00
         20 00 42 00 75 00 62 00 62 00 6c 00 65 00 2d 00
         4a 00 65 00 74 00 20 00 42 00 4a 00 2d 00 33 00
         30 00 00 00 02 00 00 00 02 00 00 00 4c 50 54 31
         00 00 00 00 00 00 00 00")
}

fn spec_announce_devices() -> Vec<DeviceAnnounceHeader> {
    match decode::<RdpdrPdu>(&spec_announce_example()).unwrap() {
        RdpdrPdu::ClientDeviceListAnnounce(announce) => announce.device_list,
        other => panic!("expected a device list announce, got {other:?}"),
    }
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(|unit| unit.to_le_bytes())
        .collect()
}

/// Builds printer announce data the way a client writes it, with room to break each field.
fn printer_data(flags: u32, driver: &[u8], name: &[u8], cached: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&flags.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes()); // CodePage
    data.extend_from_slice(&0u32.to_le_bytes()); // PnPNameLen
    data.extend_from_slice(&u32::try_from(driver.len()).unwrap().to_le_bytes());
    data.extend_from_slice(&u32::try_from(name.len()).unwrap().to_le_bytes());
    data.extend_from_slice(&u32::try_from(cached.len()).unwrap().to_le_bytes());
    data.extend_from_slice(driver);
    data.extend_from_slice(name);
    data.extend_from_slice(cached);
    data
}

// oracle: spec MS-RDPEPC §2.2.2.1 (DR_PRN_DEVICE_ANNOUNCE) and its example in §4.1.1.
#[test]
fn printer_announce_decodes_the_specification_example() {
    let devices = spec_announce_devices();
    assert_eq!(devices.len(), 3);

    let apollo = devices[0].printer_announce().expect("a printer").unwrap();
    assert_eq!(devices[0].preferred_dos_name(), "PRN4");
    assert_eq!(apollo.flags, RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT);
    assert_eq!(apollo.code_page, 0);
    assert_eq!(apollo.pnp_name.to_native().unwrap(), "");
    assert_eq!(apollo.driver_name.to_native().unwrap(), "Apollo P-1200");
    assert_eq!(apollo.printer_name.to_native().unwrap(), "Apollo P-1200");
    assert!(apollo.cached_config_data.is_empty());
    assert!(apollo.supports_xps());

    let canon = devices[1].printer_announce().expect("a printer").unwrap();
    assert_eq!(
        canon.flags,
        RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT | RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER
    );
    assert_eq!(canon.driver_name.to_native().unwrap(), "Canon Bubble-Jet BJ-30");
    assert_eq!(canon.printer_name.to_native().unwrap(), "Canon Bubble-Jet BJ-30");

    // The parallel port of the example carries no printer data to decode.
    assert_eq!(devices[2].device_type(), DeviceType::Parallel);
    assert!(devices[2].printer_announce().is_none());
}

// oracle: property round-trip
// The decoder must give back every field that `DeviceAnnounceHeader::new_printer_announce` wrote.
// That is the client encoder of this crate.
#[test]
fn printer_announce_round_trips_the_client_encoding() {
    let flags = RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER
        | RDPDR_PRINTER_ANNOUNCE_FLAG_NETWORKPRINTER
        | RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT
        | 0x8000_0000; // A flag no revision of the specification defines.
    let cached = [0x48, 0, 0, 0, 0xFF, 0x7F];
    let header =
        DeviceAnnounceHeader::new_printer_announce(9, 12, flags, "Office Driver", "B\u{fc}ro \u{2603}", &cached);

    let printer = header.printer_announce().expect("a printer").unwrap();

    assert_eq!(printer.flags, flags);
    assert_eq!(printer.code_page, 0);
    assert_eq!(printer.pnp_name.to_native().unwrap(), "");
    assert_eq!(printer.driver_name.to_native().unwrap(), "Office Driver");
    assert_eq!(printer.printer_name.to_native().unwrap(), "B\u{fc}ro \u{2603}");
    assert_eq!(printer.cached_config_data, cached);
    assert!(printer.supports_xps());
}

// oracle: reference mstsc 10.0.26100.8875 on Windows 11 build 26300.9974: the `DeviceData` bytes it sent on 2026-12-17
// for two local printers, copied from a capture of its announce to a server that advertised the general and drive sets
// only.
// Every string is UTF-16LE with a terminator, the ASCII flag is clear and the PnP name is empty.
#[test]
fn printer_announce_decodes_what_mstsc_sent_for_two_local_printers() {
    let xps_writer = hex(
        "100000000000000000000000420000003c000000000000004d006900630072006f0073006f00660074002000580050005300200044006f00630075006d0065006e00740020005700720069007400650072002000760034000000\
         4d006900630072006f0073006f00660074002000580050005300200044006f00630075006d0065006e00740020005700720069007400650072000000",
    );
    assert_eq!(xps_writer.len(), 150);
    let printer = PrinterAnnounce::decode_device_data(&xps_writer).unwrap();
    assert_eq!(printer.flags, RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT);
    assert_eq!(printer.code_page, 0);
    assert_eq!(printer.pnp_name.to_native().unwrap(), "");
    assert_eq!(
        printer.driver_name.to_native().unwrap(),
        "Microsoft XPS Document Writer v4"
    );
    assert_eq!(
        printer.printer_name.to_native().unwrap(),
        "Microsoft XPS Document Writer"
    );
    assert!(printer.cached_config_data.is_empty());
    assert!(printer.supports_xps());

    let generic = hex(
        "120000000000000000000000280000002c00000000000000470065006e00650072006900630020002f002000540065007800740020004f006e006c00790000004c00610062002000470065006e0065007200690063002000540065007800740020004f006e006c0079000000",
    );
    assert_eq!(generic.len(), 108);
    let printer = PrinterAnnounce::decode_device_data(&generic).unwrap();
    assert_eq!(
        printer.flags,
        RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER | RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT
    );
    assert_eq!(printer.driver_name.to_native().unwrap(), "Generic / Text Only");
    assert_eq!(printer.printer_name.to_native().unwrap(), "Lab Generic Text Only");
    assert!(printer.supports_xps());
}

// oracle: spec MS-RDPEPC §2.2.2.1 (DriverName is ASCII when RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII is set, Unicode
// otherwise; PrinterName is always Unicode).
#[test]
fn printer_announce_reads_an_ascii_driver_name_only_with_the_ascii_flag() {
    let ascii = printer_data(
        RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII,
        b"Generic / Text Only\0",
        &utf16("Lab"),
        &[],
    );
    let printer = PrinterAnnounce::decode_device_data(&ascii).unwrap();
    assert_eq!(printer.driver_name.to_native().unwrap(), "Generic / Text Only");
    assert_eq!(printer.printer_name.to_native().unwrap(), "Lab");

    let unicode = printer_data(0, &utf16("Generic / Text Only"), &utf16("Lab"), &[]);
    assert_eq!(
        PrinterAnnounce::decode_device_data(&unicode)
            .unwrap()
            .driver_name
            .to_native()
            .unwrap(),
        "Generic / Text Only"
    );
}

// oracle: mutant a decoder that replaces an unpaired UTF-16 unit of a printer name with U+FFFD.
// Two printers whose names differ only in such a unit would then share a name.
// MS-RDPEPC 2.2.2.1 calls the names Unicode strings and doesn't say what a server does with an unpaired unit.
#[test]
fn printer_announce_keeps_an_unpaired_surrogate_in_a_name() {
    let units: Vec<u16> = "Lab ".encode_utf16().chain([0xD800, 0]).collect();
    let name: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();

    let printer = PrinterAnnounce::decode_device_data(&printer_data(0, &utf16("Driver"), &name, &[])).unwrap();

    assert!(printer.printer_name.to_native().is_err());
    assert_eq!(&*printer.printer_name.to_wire_units(), &units[..units.len() - 1]);
}

// oracle: mutant a decoder that drops the PnP name, or rejects a string that lacks its terminator.
// MS-RDPEPC 2.2.2.1 counts the terminator in PnPNameLen and says the PnP name MUST be ignored on receipt.
// The specification doesn't decide what the decoder keeps, or whether it accepts a missing terminator.
#[test]
fn printer_announce_keeps_the_pnp_name_and_tolerates_missing_terminators() {
    let mut data = Vec::new();
    data.extend_from_slice(&0u32.to_le_bytes()); // Flags
    data.extend_from_slice(&0u32.to_le_bytes()); // CodePage
    data.extend_from_slice(&8u32.to_le_bytes()); // PnPNameLen
    data.extend_from_slice(&4u32.to_le_bytes()); // DriverNameLen: no terminator
    data.extend_from_slice(&0u32.to_le_bytes()); // PrintNameLen: empty
    data.extend_from_slice(&0u32.to_le_bytes()); // CachedFieldsLen
    data.extend_from_slice(&utf16("PnP"));
    data.extend_from_slice(&utf16("Dr")[..4]);

    let printer = PrinterAnnounce::decode_device_data(&data).unwrap();

    assert_eq!(printer.pnp_name.to_native().unwrap(), "PnP");
    assert_eq!(printer.driver_name.to_native().unwrap(), "Dr");
    assert_eq!(printer.printer_name.to_native().unwrap(), "");
}

// oracle: mutant a decoder that rejects the bytes after the cached configuration, or keeps them as part of it.
// MS-RDPEPC 2.2.2.1 gives no rule for bytes beyond the four fields.
#[test]
fn printer_announce_ignores_bytes_after_the_cached_configuration() {
    let mut data = printer_data(0, &utf16("Driver"), &utf16("Name"), &[1, 2, 3]);
    data.extend_from_slice(&[0xAA; 7]);

    let printer = PrinterAnnounce::decode_device_data(&data).unwrap();

    assert_eq!(printer.cached_config_data, [1, 2, 3]);
}

// oracle: spec MS-RDPEPC §2.2.2.1 (every length field counts the bytes of the field that follows, so a length that the
// data cannot satisfy is malformed) and MS-RDPEFS §3.1.5.2 (a packet shorter than its declared length is an error).
#[test]
fn printer_announce_rejects_truncated_data() {
    let whole = printer_data(0, &utf16("Driver"), &utf16("Name"), &[1, 2, 3, 4]);
    assert!(PrinterAnnounce::decode_device_data(&whole).is_ok());

    // Every proper prefix is short of the fixed part or of one of the variable fields.
    for length in 0..whole.len() {
        assert!(
            PrinterAnnounce::decode_device_data(&whole[..length]).is_err(),
            "a prefix of {length} bytes decoded"
        );
    }
}

// oracle: spec MS-RDPEPC §2.2.2.1 (the length fields are 32-bit counts of bytes that must be present).
#[test]
fn printer_announce_rejects_length_fields_past_the_data() {
    let valid = printer_data(0, &utf16("Driver"), &utf16("Name"), &[1, 2, 3, 4]);

    // PnPNameLen, DriverNameLen, PrintNameLen and CachedFieldsLen.
    for (name, offset) in [
        ("PnPNameLen", 8),
        ("DriverNameLen", 12),
        ("PrintNameLen", 16),
        ("CachedFieldsLen", 20),
    ] {
        for oversized in [
            u32::MAX,
            0x8000_0000,
            0x0100_0000,
            u32::try_from(valid.len()).unwrap() + 2,
        ] {
            let mut data = valid.clone();
            data[offset..offset + 4].copy_from_slice(&oversized.to_le_bytes());
            assert!(
                PrinterAnnounce::decode_device_data(&data).is_err(),
                "{name} = {oversized:#x} decoded"
            );
        }
    }
}

// oracle: spec MS-RDPEPC §2.2.2.1 (PnPName, PrinterName and a Unicode DriverName are Unicode strings, two bytes per
// code unit).
#[test]
fn printer_announce_rejects_an_odd_unicode_length() {
    let mut odd_name = utf16("Name");
    odd_name.pop();
    assert!(PrinterAnnounce::decode_device_data(&printer_data(0, &utf16("Driver"), &odd_name, &[])).is_err());

    let mut odd_driver = utf16("Driver");
    odd_driver.pop();
    assert!(PrinterAnnounce::decode_device_data(&printer_data(0, &odd_driver, &utf16("Name"), &[])).is_err());

    // The same length is fine for an ASCII driver name, which counts one byte per character.
    let ascii = printer_data(RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII, b"Odd\0\0", &utf16("Name"), &[]);
    assert_eq!(
        PrinterAnnounce::decode_device_data(&ascii)
            .unwrap()
            .driver_name
            .to_native()
            .unwrap(),
        "Odd"
    );
}

// oracle: mutant a decoder that returns printer data for a device that isn't a printer.
#[test]
fn only_a_printer_has_printer_announce_data() {
    let mut devices = Devices::new();
    devices.add_drive(7, "Docs".to_owned());
    let drive = &devices.clone_inner()[0];

    assert_eq!(drive.device_type(), DeviceType::Filesystem);
    assert!(drive.printer_announce().is_none());
}

/// A server backend that can ask for the printer capability and XPS, and records what it was told.
#[derive(Debug, Default)]
struct PrinterServerBackend {
    advertise_printer: bool,
    accept_every_device: bool,
    want_xps: bool,
    announced: Vec<u32>,
    xps_asked: Vec<(u32, String)>,
    create_completions: Vec<(NtStatus, u32, Information)>,
    write_completions: Vec<(NtStatus, u32)>,
    close_completions: Vec<NtStatus>,
}

impl_as_any!(PrinterServerBackend);

impl RdpdrServerBackend for PrinterServerBackend {
    fn capabilities(&self) -> Capabilities {
        let mut capabilities = Capabilities::new();
        capabilities.add_drive();
        if self.advertise_printer {
            capabilities.add_printer();
        }
        capabilities
    }

    fn on_device_announce(&mut self, devices: &[DeviceAnnounceHeader]) -> Vec<(u32, bool)> {
        self.announced
            .extend(devices.iter().map(DeviceAnnounceHeader::device_id));
        devices
            .iter()
            .map(|device| {
                (
                    device.device_id(),
                    self.accept_every_device || device.device_type() == DeviceType::Print,
                )
            })
            .collect()
    }

    fn use_xps(&mut self, device_id: u32, printer: &PrinterAnnounce) -> bool {
        self.xps_asked
            .push((device_id, printer.printer_name.to_native().unwrap().into_owned()));
        self.want_xps
    }

    fn on_device_remove(&mut self, _device_ids: &[u32]) {}
    fn on_client_name(&mut self, _computer_name: &str) {}

    fn on_create_complete(&mut self, response: &DeviceCreateResponse) -> PduResult<()> {
        self.create_completions.push((
            response.device_io_reply.io_status,
            response.file_id,
            response.information.clone(),
        ));
        Ok(())
    }
    fn on_close_complete(&mut self, response: &DeviceCloseResponse) -> PduResult<()> {
        self.close_completions.push(response.device_io_response.io_status);
        Ok(())
    }
    fn on_read_complete(&mut self, _response: &DeviceReadResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_write_complete(&mut self, response: &DeviceWriteResponse) -> PduResult<()> {
        self.write_completions
            .push((response.device_io_reply.io_status, response.length));
        Ok(())
    }
    fn on_flush_buffers_complete(&mut self, _response: &DeviceFlushBuffersResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_device_control_complete(&mut self, _response: &DeviceControlResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_query_information_complete(&mut self, _response: &ClientDriveQueryInformationResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_set_information_complete(&mut self, _response: &ClientDriveSetInformationResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_query_directory_complete(&mut self, _response: &ClientDriveQueryDirectoryResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_notify_change_directory_complete(
        &mut self,
        _response: &ClientDriveNotifyChangeDirectoryResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_query_volume_information_complete(
        &mut self,
        _response: &ClientDriveQueryVolumeInformationResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn on_lock_control_complete(&mut self, _response: &ClientDriveLockControlResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_query_security_complete(&mut self, _response: &ClientDriveQuerySecurityResponse) -> PduResult<()> {
        Ok(())
    }
    fn on_set_security_complete(&mut self, _response: &ClientDriveSetSecurityResponse) -> PduResult<()> {
        Ok(())
    }
}

fn backend(server: &RdpdrServer) -> &PrinterServerBackend {
    server.downcast_backend::<PrinterServerBackend>().unwrap()
}

/// The capability request the server sends after the client's name, decoded.
fn server_capability_request(backend: PrinterServerBackend) -> Vec<u8> {
    let mut server = RdpdrServer::new(Box::new(backend));
    let client_id = {
        let started = server.start().unwrap();
        read_u32(&started[0].encode_unframed_pdu().unwrap()[8..])
    };
    let reply = encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
        version_major: 1,
        version_minor: VERSION_MINOR_RDP51,
        client_id,
        kind: VersionAndIdPduKind::ClientAnnounceReply,
    }))
    .unwrap();
    server.process(&reply).unwrap();
    let name = encode_vec(&RdpdrPdu::ClientNameRequest(ClientNameRequest::new(
        "client".to_owned(),
        ClientNameRequestUnicodeFlag::Unicode,
    )))
    .unwrap();
    let messages = server.process(&name).unwrap();
    messages[0].encode_unframed_pdu().unwrap()
}

// oracle: spec MS-RDPEFS §4.8 (the Server Core Capability Request example: the header, the number of sets, the 44 byte
// general set, then one 8 byte CAPABILITY_HEADER for each other set) and §2.2.2.7.2 (Printer Capability Set).
#[test]
fn server_advertises_general_and_drive_unless_the_backend_asks_for_more() {
    const DRIVE_SET: [u8; 8] = [0x04, 0x00, 0x08, 0x00, 0x02, 0x00, 0x00, 0x00];
    const PRINTER_SET: [u8; 8] = [0x02, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00];

    let default_request = server_capability_request(PrinterServerBackend::default());
    // RDPDR_CTYP_CORE, PAKID_CORE_SERVER_CAPABILITY, two sets, Padding.
    assert_eq!(default_request[..8], [0x72, 0x44, 0x50, 0x53, 0x02, 0x00, 0x00, 0x00]);
    // CAP_GENERAL_TYPE with CapabilityLength 44, then the one set that follows it.
    assert_eq!(default_request[8..12], [0x01, 0x00, 0x2c, 0x00]);
    assert_eq!(default_request[52..], DRIVE_SET);

    let printer_request = server_capability_request(PrinterServerBackend {
        advertise_printer: true,
        ..PrinterServerBackend::default()
    });
    assert_eq!(printer_request[..8], [0x72, 0x44, 0x50, 0x53, 0x03, 0x00, 0x00, 0x00]);
    assert_eq!(printer_request[8..52], default_request[8..52]);
    let mut sets = [&printer_request[52..60], &printer_request[60..]];
    sets.sort_unstable();
    assert_eq!(sets, [&PRINTER_SET[..], &DRIVE_SET[..]]);
}

fn active_server(backend: PrinterServerBackend) -> RdpdrServer {
    let mut server = RdpdrServer::new(Box::new(backend));
    handshake_to_active(&mut server);
    server
}

fn announce(server: &mut RdpdrServer, devices: Vec<DeviceAnnounceHeader>) -> Vec<(u32, NtStatus)> {
    let encoded = encode_vec(&RdpdrPdu::ClientDeviceListAnnounce(ClientDeviceListAnnounce {
        device_list: devices,
    }))
    .unwrap();
    server
        .process(&encoded)
        .unwrap()
        .iter()
        .map(|message| {
            let bytes = message.encode_unframed_pdu().unwrap();
            assert_eq!(&bytes[..4], &[0x72, 0x44, 0x72, 0x64]); // RDPDR_CTYP_CORE, PAKID_CORE_DEVICE_REPLY
            (read_u32(&bytes[4..]), ntstatus_at(&bytes, 8))
        })
        .collect()
}

fn printer(device_id: u32, flags: u32) -> DeviceAnnounceHeader {
    DeviceAnnounceHeader::new_printer_announce(device_id, device_id, flags, "Driver", "Office", &[])
}

// oracle: spec MS-RDPEPC §3.3.5.1.1 (the server creates a queue per announced printer) and MS-RDPEFS §3.3.5.1.9 (one
// Server Device Announce Response per device, with the result of its initialization).
#[test]
fn server_hands_the_announced_printers_of_the_specification_example_to_the_backend() {
    let mut server = active_server(PrinterServerBackend::default());
    let results = {
        let messages = server.process(&spec_announce_example()).unwrap();
        messages
            .iter()
            .map(|message| {
                let bytes = message.encode_unframed_pdu().unwrap();
                (read_u32(&bytes[4..]), ntstatus_at(&bytes, 8))
            })
            .collect::<Vec<_>>()
    };

    // The backend accepts printers only: the parallel port is refused.
    assert_eq!(
        results,
        [
            (4, NtStatus::SUCCESS),
            (3, NtStatus::SUCCESS),
            (2, NtStatus::ACCESS_DENIED)
        ]
    );
    assert_eq!(backend(&server).announced, [4, 3, 2]);
}

/// A Client Device List Announce Request of printers whose announce data is given as is.
fn announce_pdu_with_printer_data(printers: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut pdu = hex("72 44 41 44");
    pdu.extend_from_slice(&u32::try_from(printers.len()).unwrap().to_le_bytes());
    for (device_id, data) in printers {
        pdu.extend_from_slice(&4u32.to_le_bytes()); // RDPDR_DTYP_PRINT
        pdu.extend_from_slice(&device_id.to_le_bytes());
        pdu.extend_from_slice(b"PRN1\0\0\0\0");
        pdu.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
        pdu.extend_from_slice(data);
    }
    pdu
}

// oracle: spec MS-RDPEPC §2.2.2.1 (the announce data has the layout its length fields describe) and
// MS-RDPEFS §3.3.5.1.1 (the server answers every announced device with the result of its initialization).
// MS-RDPEFS §3.1.5.2 says a malformed packet SHOULD end the channel; the server ends only the one printer instead,
// since the framing of the announce is intact.
#[test]
fn server_refuses_only_the_printer_whose_announce_data_is_malformed() {
    let mut server = active_server(PrinterServerBackend::default());
    let valid = printer_data(0, &utf16("Driver"), &utf16("Office"), &[]);
    let mut malformed = valid.clone();
    malformed[12..16].copy_from_slice(&u32::MAX.to_le_bytes()); // DriverNameLen

    let messages = server
        .process(&announce_pdu_with_printer_data(&[(5, malformed), (6, valid)]))
        .unwrap();
    let results = messages
        .iter()
        .map(|message| {
            let bytes = message.encode_unframed_pdu().unwrap();
            (read_u32(&bytes[4..]), ntstatus_at(&bytes, 8))
        })
        .collect::<Vec<_>>();

    // oracle: mutant a server that answers the malformed printer with another status.
    // MS-RDPEFS 3.3.5.1.1 only asks for the appropriate NTSTATUS code.
    assert!(results.contains(&(5, NtStatus::INVALID_PARAMETER)));
    assert!(results.contains(&(6, NtStatus::SUCCESS)));
    // oracle: mutant a server that hands the refused printer to the backend, or keeps it as a printer.
    // MS-RDPEFS 3.1.1 has a refused device go unredirected, and doesn't say whether the backend is shown it first.
    // The write below only shows that the server doesn't treat the device as a printer.
    // The generic write path doesn't check that its device was accepted.
    assert_eq!(backend(&server).announced, [6]);
    assert!(server.drive_write(5, 1, vec![0], 0).is_ok());
}

fn io_response(device_id: u32, completion_id: u32, status: NtStatus) -> DeviceIoResponse {
    DeviceIoResponse {
        device_id,
        completion_id,
        io_status: status,
    }
}

fn create_completion(device_id: u32, completion_id: u32, status: NtStatus, file_id: u32) -> Vec<u8> {
    encode_vec(&RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
        device_io_reply: io_response(device_id, completion_id, status),
        file_id,
        information: Information::FILE_OPENED,
    }))
    .unwrap()
}

fn write_completion(device_id: u32, completion_id: u32, length: u32) -> Vec<u8> {
    encode_vec(&RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
        device_io_reply: io_response(device_id, completion_id, NtStatus::SUCCESS),
        length,
    }))
    .unwrap()
}

fn close_completion(device_id: u32, completion_id: u32) -> Vec<u8> {
    encode_vec(&RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
        device_io_response: io_response(device_id, completion_id, NtStatus::SUCCESS),
    }))
    .unwrap()
}

fn create_job(server: &mut RdpdrServer, device_id: u32, file_id: u32) {
    let messages = server
        .drive_create(
            device_id,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let completion_id = completion_id_of(&messages[0]);
    server
        .process(&create_completion(device_id, completion_id, NtStatus::SUCCESS, file_id))
        .unwrap();
}

// oracle: spec MS-RDPEPC §2.2.2.7 (DR_PRN_CREATE_REQ: PathLength MUST be 0 for a printer) and its example in §4.1.7,
// which this request reproduces byte for byte.
#[test]
fn printer_create_request_has_no_path_and_matches_the_specification_example() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);

    let messages = server
        .drive_create(
            2,
            "\\a path a printer does not take",
            DesiredAccess::GENERIC_READ,
            CreateDisposition::FILE_CREATE,
            CreateOptions::FILE_DIRECTORY_FILE,
        )
        .unwrap();

    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].encode_unframed_pdu().unwrap(),
        hex("72 44 52 49 02 00 00 00 00 00 00 00 00 00 00 00
             00 00 00 00 00 00 00 00 9f 01 12 00 00 00 00 00
             00 00 00 00 00 00 00 00 03 00 00 00 01 00 00 00
             40 00 00 00 00 00 00 00")
    );
}

// oracle: spec MS-RDPEPC §2.2.2.7 (the client's view of the same request: PathLength 0, so no path follows) and
// MS-RDPEFS §2.2.1.4.1.
#[test]
fn printer_create_request_decodes_with_the_client_decoder_to_an_empty_path() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    let messages = server
        .drive_create(
            2,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let bytes = messages[0].encode_unframed_pdu().unwrap();

    let mut src = ironrdp_core::ReadCursor::new(&bytes[4..]);
    let header = DeviceIoRequest::decode(&mut src).unwrap();
    let request = DeviceCreateRequest::decode(header, &mut src).unwrap();

    assert_eq!(request.device_io_request.major_function, MajorFunction::Create);
    assert_eq!(request.path, "");
    assert!(src.is_empty());
    // oracle: mutant a printer create that takes the path encoding of a drive create, which carries a NUL terminator.
    // The drive request's own PathLength is existing behavior that the specification doesn't state for this case.
    let mut drive_server = active_server(PrinterServerBackend::default());
    let drive_create = drive_server
        .drive_create(
            99,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    assert_eq!(read_u32(&drive_create[0].encode_unframed_pdu().unwrap()[52..]), 2);
}

// oracle: spec MS-RDPEPC §3.3.5.1.9 (a write is sent only after the create response).
#[test]
fn printer_job_writes_follow_the_create_response_and_each_other() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);

    // No job is open before a create has completed.
    assert!(server.drive_write(2, 7, vec![1], 0).is_err());

    let create = server
        .drive_create(
            2,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let create_id = completion_id_of(&create[0]);
    assert!(
        server.drive_write(2, 7, vec![1], 0).is_err(),
        "the create is not answered yet"
    );

    server
        .process(&create_completion(2, create_id, NtStatus::SUCCESS, 7))
        .unwrap();
    assert_eq!(
        backend(&server).create_completions,
        [(NtStatus::SUCCESS, 7, Information::FILE_OPENED)]
    );
    assert!(
        server.drive_write(2, 8, vec![1], 0).is_err(),
        "only the FileId of the create response is open"
    );

    let first = server.drive_write(2, 7, b"first".to_vec(), 99).unwrap();
    assert_eq!(first.len(), 1);
    // oracle: mutant a server that sends a second write before the first is answered.
    // MS-RDPEFS 3.3.5.2.9 asks for that wait only without ENABLE_ASYNCIO, and this server always waits.
    assert!(
        server.drive_write(2, 7, b"second".to_vec(), 0).is_err(),
        "the first write is not answered yet"
    );

    server
        .process(&write_completion(2, completion_id_of(&first[0]), 5))
        .unwrap();
    assert_eq!(backend(&server).write_completions, [(NtStatus::SUCCESS, 5)]);
    let second = server.drive_write(2, 7, b"second".to_vec(), 0).unwrap();
    assert_eq!(second.len(), 1);
}

// oracle: mutant a server that clears the write in flight only after the completion decoded.
// A write response that cannot be decoded ends the request, so the job must be free for its next write.
#[test]
fn a_write_response_that_cannot_be_decoded_does_not_block_the_job() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    let create = server
        .drive_create(
            2,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    server
        .process(&create_completion(
            2,
            completion_id_of(&create[0]),
            NtStatus::SUCCESS,
            7,
        ))
        .unwrap();
    let first = server.drive_write(2, 7, b"first".to_vec(), 0).unwrap();

    let mut response = write_completion(2, completion_id_of(&first[0]), 5);
    response.pop();
    assert!(server.process(&response).is_err());

    assert!(server.drive_write(2, 7, b"second".to_vec(), 0).is_ok());
}

// oracle: spec MS-RDPEPC §3.3.5.1.10 (the server aborts the printer operation when the create request failed).
#[test]
fn failed_printer_create_opens_no_job() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    let create = server
        .drive_create(
            2,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();

    server
        .process(&create_completion(
            2,
            completion_id_of(&create[0]),
            NtStatus::ACCESS_DENIED,
            7,
        ))
        .unwrap();

    // The backend still hears the failure, and nothing can be written to or closed under the FileId it carried.
    assert_eq!(backend(&server).create_completions[0].0, NtStatus::ACCESS_DENIED);
    assert!(server.drive_write(2, 7, vec![1], 0).is_err());
    assert!(server.drive_close(2, 7).is_err());
}

// oracle: spec MS-RDPEPC §2.2.2.10 (DR_PRN_CREATE_RSP has no Information field) and MS-RDPEFS §2.2.1.5.1 (Information
// is optional) with its footnote 7 (all Windows clients skip it when IoStatus is 0 for a printer): the server then
// takes Information as 0.
#[test]
fn printer_create_response_may_omit_the_information_field() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    let create = server
        .drive_create(
            2,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let mut response = create_completion(2, completion_id_of(&create[0]), NtStatus::SUCCESS, 7);
    assert_eq!(
        response.len(),
        4 + 12 + 4 + 1,
        "header, DeviceIoReply, FileId, Information"
    );
    response.pop();

    server.process(&response).unwrap();

    assert_eq!(
        backend(&server).create_completions,
        [(NtStatus::SUCCESS, 7, Information::empty())]
    );
    assert!(server.drive_write(2, 7, vec![1], 0).is_ok());
}

// oracle: spec MS-RDPEPC §2.2.2.10 (DR_PRN_CREATE_RSP is the completion header and FileId, whatever the status) and
// §3.3.5.1.10 (a failed create aborts the operation, so no job opens).
// A failed printer create reaches the backend with Information as 0.
#[test]
fn printer_create_response_with_a_failure_status_may_end_at_the_file_id() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    let create = server
        .drive_create(
            2,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let mut response = create_completion(2, completion_id_of(&create[0]), NtStatus::ACCESS_DENIED, 7);
    response.pop();

    server.process(&response).unwrap();

    assert_eq!(
        backend(&server).create_completions,
        [(NtStatus::ACCESS_DENIED, 7, Information::empty())]
    );
    assert!(
        server.drive_write(2, 7, vec![1], 0).is_err(),
        "a failed create opens no job"
    );

    // oracle: mutant a decoder that ignores an Information byte that a printer does send.
    // A client that does send Information has it read.
    let create = server
        .drive_create(
            2,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    server
        .process(&create_completion(
            2,
            completion_id_of(&create[0]),
            NtStatus::ACCESS_DENIED,
            8,
        ))
        .unwrap();
    assert_eq!(
        backend(&server).create_completions[1],
        (NtStatus::ACCESS_DENIED, 8, Information::FILE_OPENED)
    );
}

// oracle: mutant a decoder that lets a drive's failed create response end at FileId.
// MS-RDPEFS 2.2.1.5.1 draws Information as optional and names only an IoStatus of 0 as a case where it may be skipped.
// The decoder keeps that for every device that isn't a printer.
#[test]
fn a_drive_create_response_without_information_is_only_accepted_on_success() {
    let mut server = active_server(PrinterServerBackend {
        accept_every_device: true,
        ..PrinterServerBackend::default()
    });
    let mut devices = Devices::new();
    devices.add_drive(3, "Docs".to_owned());
    announce(&mut server, devices.clone_inner());
    let create = server
        .drive_create(
            3,
            "\\file",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let mut response = create_completion(3, completion_id_of(&create[0]), NtStatus::ACCESS_DENIED, 7);
    response.pop();

    assert!(server.process(&response).is_err());

    // oracle: spec MS-RDPEFS §2.2.1.5.1 (Information may be skipped when IoStatus is 0, and the server takes it as 0).
    let create = server
        .drive_create(
            3,
            "\\file",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let mut response = create_completion(3, completion_id_of(&create[0]), NtStatus::SUCCESS, 9);
    response.pop();

    server.process(&response).unwrap();

    assert_eq!(
        backend(&server).create_completions,
        [(NtStatus::SUCCESS, 9, Information::empty())]
    );
}

// oracle: mutant a decoder that accepts a printer's create response cut off inside FileId.
// MS-RDPEFS 3.1.5.2 says a packet shorter than its expected length SHOULD end the channel.
#[test]
fn printer_create_response_cut_off_inside_the_file_id_is_refused() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    let create = server
        .drive_create(
            2,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let mut response = create_completion(2, completion_id_of(&create[0]), NtStatus::SUCCESS, 7);
    response.truncate(response.len() - 2);
    assert!(server.process(&response).is_err());
}

// oracle: spec MS-RDPEPC §3.3.5.1.8 (the server sends a close when the job is done), §3.3.5.1.11 (it ignores the close
// response after validating it) and §2.2.2.8 (DR_PRN_CLOSE_REQ is a DR_CLOSE_REQ, 56 bytes with the header).
#[test]
fn printer_job_ends_with_a_close() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    assert!(server.drive_close(2, 7).is_err(), "no job is open");
    create_job(&mut server, 2, 7);

    let close = server.drive_close(2, 7).unwrap();

    assert_eq!(close.len(), 1);
    let bytes = close[0].encode_unframed_pdu().unwrap();
    assert_eq!(bytes.len(), 56);
    assert_eq!(&bytes[..4], &[0x72, 0x44, 0x52, 0x49]);
    assert_eq!(read_u32(&bytes[4..]), 2, "DeviceId");
    assert_eq!(read_u32(&bytes[8..]), 7, "FileId");
    assert_eq!(read_u32(&bytes[16..]), 2, "MajorFunction is IRP_MJ_CLOSE");
    assert!(bytes[24..].iter().all(|&byte| byte == 0), "padding");

    assert!(server.drive_write(2, 7, vec![1], 0).is_err(), "the job is closed");
    assert!(server.drive_close(2, 7).is_err(), "the job is closed");
    server
        .process(&close_completion(2, completion_id_of(&close[0])))
        .unwrap();
    assert_eq!(backend(&server).close_completions, [NtStatus::SUCCESS]);
}

fn assert_using_xps(message: &SvcMessage, printer_id: u32) {
    // oracle: spec MS-RDPEPC §2.2.2.2 and its example in §4.1.2: RDPDR_CTYP_PRN, PAKID_PRN_USING_XPS, PrinterId, Flags
    // (unused, ignored on receipt).
    let bytes = message.encode_unframed_pdu().unwrap();
    let mut expected = vec![0x52, 0x50, 0x43, 0x55];
    expected.extend_from_slice(&printer_id.to_le_bytes());
    assert_eq!(&bytes[..8], expected.as_slice());
    assert_eq!(bytes.len(), 12);
}

// oracle: spec MS-RDPEPC §3.3.5.1.2 (a server that chooses XPS MUST send DR_PRN_USING_XPS before any data in a Printer
// Write Request) and §3.1.1.2 (the server MAY choose XPS for a printer that announced
// RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT).
#[test]
fn xps_mode_is_sent_before_the_first_write_of_each_job() {
    let mut server = active_server(PrinterServerBackend {
        want_xps: true,
        ..PrinterServerBackend::default()
    });
    announce(&mut server, vec![printer(2, RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT)]);
    assert_eq!(backend(&server).xps_asked, [(2, "Office".to_owned())]);

    create_job(&mut server, 2, 7);
    let first = server.drive_write(2, 7, b"<xps/>".to_vec(), 0).unwrap();
    assert_eq!(first.len(), 2);
    assert_using_xps(&first[0], 2);
    assert_eq!(&first[1].encode_unframed_pdu().unwrap()[..4], &[0x72, 0x44, 0x52, 0x49]);

    // oracle: mutant a server that repeats the mode with every write, or sends it only for the first job of a printer.
    // The specification asks for the mode before any write data and doesn't say how long it lasts.
    // The server sends it once for each job, so that a client that leaves XPS mode when a job ends still gets it.
    server
        .process(&write_completion(2, completion_id_of(&first[1]), 6))
        .unwrap();
    let second = server.drive_write(2, 7, b"more".to_vec(), 0).unwrap();
    assert_eq!(second.len(), 1, "once per job");

    let close = server.drive_close(2, 7).unwrap();
    server
        .process(&close_completion(2, completion_id_of(&close[0])))
        .unwrap();
    create_job(&mut server, 2, 8);
    let next = server.drive_write(2, 8, b"<xps/>".to_vec(), 0).unwrap();
    assert_eq!(next.len(), 2);
    assert_using_xps(&next[0], 2);
}

// oracle: spec MS-RDPEPC §3.1.1.2 (XPS is for printers that announced the XPS flag, and using it is the server's
// choice) and §3.3.5.1.2 (the message is sent only when the server chooses XPS).
#[test]
fn xps_mode_is_sent_only_when_the_printer_supports_it_and_the_backend_chooses_it() {
    let mut server = active_server(PrinterServerBackend {
        want_xps: true,
        ..PrinterServerBackend::default()
    });
    // The backend would say yes, but this printer never announced XPS support, so it is not even asked.
    announce(&mut server, vec![printer(2, 0)]);
    assert!(backend(&server).xps_asked.is_empty());
    create_job(&mut server, 2, 7);
    assert_eq!(server.drive_write(2, 7, vec![1], 0).unwrap().len(), 1);

    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(3, RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT)]);
    assert_eq!(backend(&server).xps_asked.len(), 1);
    create_job(&mut server, 3, 7);
    assert_eq!(server.drive_write(3, 7, vec![1], 0).unwrap().len(), 1);
}

/// The PathLength a create request for `device_id` carries: 0 for a printer, 2 for a drive and the empty path.
fn create_path_length(server: &mut RdpdrServer, device_id: u32) -> u32 {
    let create = server
        .drive_create(
            device_id,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    read_u32(&create[0].encode_unframed_pdu().unwrap()[52..])
}

// oracle: mutant a server that keeps its printers when the client initializes the channel again.
// A create for a DeviceId that the client no longer announces would then still be sent as a printer create.
#[test]
fn printers_do_not_survive_a_new_initialization() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    create_job(&mut server, 2, 7);
    assert_eq!(create_path_length(&mut server, 2), 0);

    assert!(server.process(&duplicate_announce_reply()).unwrap().is_empty());
    let name_request = encode_vec(&RdpdrPdu::ClientNameRequest(ClientNameRequest::new(
        "client".to_owned(),
        ClientNameRequestUnicodeFlag::Unicode,
    )))
    .unwrap();
    server.process(&name_request).unwrap();
    let capability_response = encode_vec(&RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: vec![CapabilityMessage::new_general(0), CapabilityMessage::new_drive()],
        kind: CoreCapabilityKind::ClientCoreCapabilityResponse,
    }))
    .unwrap();
    server.process(&capability_response).unwrap();

    assert_eq!(create_path_length(&mut server, 2), 2);
}

// oracle: mutant a server that keeps treating a DeviceId as a printer after the client announces it again as a drive.
#[test]
fn a_device_announced_again_as_a_drive_is_no_longer_a_printer() {
    let mut server = active_server(PrinterServerBackend {
        accept_every_device: true,
        ..PrinterServerBackend::default()
    });
    announce(&mut server, vec![printer(2, 0)]);
    assert_eq!(create_path_length(&mut server, 2), 0);

    let mut devices = Devices::new();
    devices.add_drive(2, "Docs".to_owned());
    assert_eq!(announce(&mut server, devices.clone_inner()), [(2, NtStatus::SUCCESS)]);

    assert_eq!(create_path_length(&mut server, 2), 2);
}

// oracle: spec MS-RDPEFS §3.3.5.1.9 and §3.3.5.2.2 (a device that is removed is no longer used): a printer that goes
// away and comes back is a new printer with no open job.
#[test]
fn printer_jobs_do_not_outlive_the_printer() {
    let mut server = active_server(PrinterServerBackend::default());
    announce(&mut server, vec![printer(2, 0)]);
    create_job(&mut server, 2, 7);

    let remove = encode_vec(&RdpdrPdu::ClientDeviceListRemove(
        ironrdp_rdpdr::pdu::efs::ClientDeviceListRemove { device_list: vec![2] },
    ))
    .unwrap();
    server.process(&remove).unwrap();
    // oracle: mutant a server that keeps the queue of a printer the client removed.
    // The next announce of the DeviceId would replace the stale queue, so only a create in between shows it.
    assert_eq!(create_path_length(&mut server, 2), 2);
    announce(&mut server, vec![printer(2, 0)]);

    assert!(server.drive_write(2, 7, vec![1], 0).is_err());
}

/// What the client side printer backend of the in-process exchange saw.
#[derive(Debug, Default)]
struct ClientPrinterLog {
    create_path_lengths: Vec<usize>,
    xps_switches: Vec<u32>,
    events: Vec<&'static str>,
    written: Vec<u8>,
}

#[derive(Debug)]
struct ClientPrinterBackend {
    log: Arc<Mutex<ClientPrinterLog>>,
    file_id: u32,
}

impl_as_any!(ClientPrinterBackend);

impl RdpdrBackend for ClientPrinterBackend {
    fn handle_server_device_announce_response(&mut self, _pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }

    fn handle_drive_io_request(&mut self, _req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }

    fn prints_xps(&self) -> bool {
        true
    }

    fn handle_printer_using_xps(&mut self, device_id: u32) -> PduResult<()> {
        let mut log = self.log.lock().unwrap();
        log.xps_switches.push(device_id);
        log.events.push("xps");
        Ok(())
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        let mut log = self.log.lock().unwrap();
        Ok(vec![SvcMessage::from(match req {
            PrinterIoRequest::Create(request) => {
                log.events.push("create");
                log.create_path_lengths.push(request.path.len());
                RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(request.device_io_request, NtStatus::SUCCESS),
                    file_id: self.file_id,
                    information: Information::FILE_OPENED,
                })
            }
            PrinterIoRequest::Write(request) => {
                log.events.push("write");
                log.written.extend_from_slice(&request.write_data);
                RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(request.device_io_request, NtStatus::SUCCESS),
                    length: u32::try_from(request.write_data.len()).unwrap(),
                })
            }
            PrinterIoRequest::Close(request) => {
                log.events.push("close");
                RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
                    device_io_response: DeviceIoResponse::new(request.device_io_request, NtStatus::SUCCESS),
                })
            }
        })])
    }
}

/// Delivers messages between the two processors until neither has anything left to say.
fn exchange(server: &mut RdpdrServer, client: &mut Rdpdr, mut to_client: Vec<SvcMessage>) {
    let mut to_server = Vec::new();
    while !to_client.is_empty() || !to_server.is_empty() {
        for message in core::mem::take(&mut to_client) {
            to_server.extend(client.process(&message.encode_unframed_pdu().unwrap()).unwrap());
        }
        for message in core::mem::take(&mut to_server) {
            to_client.extend(server.process(&message.encode_unframed_pdu().unwrap()).unwrap());
        }
    }
}

// oracle: spec MS-RDPEPC §3.3.5.1.1 (announce), §3.3.5.1.2 (XPS mode), §3.3.5.1.7 to §3.3.5.1.12 (create, write, close
// and their responses), exercised between the client printer support and the server.
#[test]
fn print_job_runs_between_the_client_printer_and_the_server() {
    let log = Arc::new(Mutex::new(ClientPrinterLog::default()));
    let mut client = Rdpdr::new(
        Box::new(ClientPrinterBackend {
            log: Arc::clone(&log),
            file_id: 41,
        }),
        "client".to_owned(),
    )
    .with_redirected_printer(
        RdpdrPrinter::new(5, "Office".to_owned(), "Office Driver".to_owned())
            .with_network(false)
            .with_xps(true),
    );
    let mut server = RdpdrServer::new(Box::new(PrinterServerBackend {
        advertise_printer: true,
        want_xps: true,
        ..PrinterServerBackend::default()
    }));

    let started = server.start().unwrap();
    exchange(&mut server, &mut client, started);

    // The client announced its printer only because the server advertised the printer capability set.
    assert_eq!(backend(&server).announced, [5]);
    assert_eq!(backend(&server).xps_asked, [(5, "Office".to_owned())]);

    let create = server
        .drive_create(
            5,
            "",
            DesiredAccess::empty(),
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    exchange(&mut server, &mut client, create);
    let (status, file_id, _) = backend(&server).create_completions[0].clone();
    assert_eq!((status, file_id), (NtStatus::SUCCESS, 41));

    for chunk in [&b"first "[..], &b"second"[..]] {
        let write = server.drive_write(5, file_id, chunk.to_vec(), 0).unwrap();
        exchange(&mut server, &mut client, write);
    }
    let close = server.drive_close(5, file_id).unwrap();
    exchange(&mut server, &mut client, close);

    let log = log.lock().unwrap();
    // The XPS switch reaches the client before the first byte of the job, and only once.
    assert_eq!(log.events, ["create", "xps", "write", "write", "close"]);
    assert_eq!(log.xps_switches, [5]);
    assert_eq!(log.create_path_lengths, [0]);
    assert_eq!(log.written, b"first second");
    assert_eq!(
        backend(&server).write_completions,
        [(NtStatus::SUCCESS, 6), (NtStatus::SUCCESS, 6)]
    );
    assert_eq!(backend(&server).close_completions, [NtStatus::SUCCESS]);
}

// oracle: mutant a client that announces its printer to a server that did not advertise the printer set.
// This is the policy of this crate's own client.
// MS-RDPEFS 2.2.2.7 only has the server advertise the device sets it supports, and mstsc announces its printers to a
// server without the printer set.
#[test]
fn client_printer_is_not_announced_to_a_server_that_does_not_advertise_printers() {
    let mut client = Rdpdr::new(
        Box::new(ClientPrinterBackend {
            log: Arc::new(Mutex::new(ClientPrinterLog::default())),
            file_id: 41,
        }),
        "client".to_owned(),
    )
    .with_printer(5, "Office".to_owned());
    let mut server = RdpdrServer::new(Box::new(PrinterServerBackend::default()));

    let started = server.start().unwrap();
    exchange(&mut server, &mut client, started);

    assert!(backend(&server).announced.is_empty());
}

// oracle: mutant a server that drops a device announce which arrives before the capability exchange has ended.
// MS-RDPEFS 3.3.5.1.9 has the server initialize the announced devices and doesn't say what happens to an announce that
// arrives early.
#[test]
fn printer_announced_during_the_capability_exchange_is_registered() {
    let mut server = RdpdrServer::new(Box::new(PrinterServerBackend::default()));
    handshake_to_capability_exchange(&mut server);

    assert_eq!(announce(&mut server, vec![printer(2, 0)]), [(2, NtStatus::SUCCESS)]);
    assert_eq!(backend(&server).announced, [2]);
}
