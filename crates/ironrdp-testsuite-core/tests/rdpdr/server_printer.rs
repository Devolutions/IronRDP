//! Server-side printer redirection: the printer capability, decoding printer announces, and opening print jobs.

use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    ClientDeviceListAnnounce, ClientNameRequest, ClientNameRequestUnicodeFlag, DeviceAnnounceHeader, Devices,
    RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII, RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER,
    RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT, VERSION_MINOR_RDP51, VersionAndIdPdu, VersionAndIdPduKind,
};
use ironrdp_rdpdr::server::{RdpdrServer, RdpdrServerMessage};
use ironrdp_svc::SvcProcessor as _;

use super::{TrackingServerBackend, completion_id_of, handshake_to_active, read_u32};

/// The capability types of the server's Server Core Capability Request.
fn advertised_capabilities(redirects_printers: bool) -> Vec<u16> {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend {
        redirects_printers,
        ..TrackingServerBackend::default()
    }));
    let started = server.start().unwrap();
    let client_id = read_u32(&started[0].encode_unframed_pdu().unwrap()[4..]);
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
    let sent = server.process(&name).unwrap();
    let request = sent[0].encode_unframed_pdu().unwrap();
    assert_eq!(&request[..4], &[0x72, 0x44, 0x50, 0x53]); // RDPDR_CTYP_CORE, PAKID_CORE_SERVER_CAPABILITY

    // numCapabilities (2 bytes) and Padding (2 bytes), then CAPABILITY_HEADER structures of CapabilityType
    // (2 bytes) and CapabilityLength (2 bytes), each length covering its header.
    let count = u16::from_le_bytes([request[4], request[5]]);
    let mut offset = 8;
    let mut types = Vec::new();
    for _ in 0..count {
        types.push(u16::from_le_bytes([request[offset], request[offset + 1]]));
        offset += usize::from(u16::from_le_bytes([request[offset + 2], request[offset + 3]]));
    }
    assert_eq!(offset, request.len());
    types
}

// oracle: spec MS-RDPEFS 2.2.2.7: CAP_GENERAL_TYPE 0x0001, CAP_PRINTER_TYPE 0x0002, CAP_DRIVE_TYPE 0x0004.
// mutant: advertising printers to every client, or never.
#[test]
fn printer_capability_is_advertised_only_to_invite_printers() {
    assert_eq!(advertised_capabilities(false), [0x0001, 0x0004]);
    assert_eq!(advertised_capabilities(true), [0x0001, 0x0004, 0x0002]);
}

fn announced(device: DeviceAnnounceHeader) -> DeviceAnnounceHeader {
    let encoded = encode_vec(&RdpdrPdu::ClientDeviceListAnnounce(ClientDeviceListAnnounce {
        device_list: vec![device],
    }))
    .unwrap();
    announced_bytes(&encoded)
}

fn announced_bytes(encoded: &[u8]) -> DeviceAnnounceHeader {
    let RdpdrPdu::ClientDeviceListAnnounce(mut announce) = decode::<RdpdrPdu>(encoded).unwrap() else {
        panic!("expected a device list announce");
    };
    announce.device_list.remove(0)
}

// oracle: spec MS-RDPEPC 2.2.2.1 field order Flags, CodePage, PnPNameLen, DriverNameLen, PrintNameLen,
// CachedFieldsLen, then the names and the cached data.
// mutant: reading the driver name as the printer name, or dropping the cached data.
#[test]
fn printer_announce_decodes_the_names_flags_and_cached_data() {
    let device = announced(DeviceAnnounceHeader::new_printer_announce(
        7,
        3,
        RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER | RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT,
        "Contoso PCL6",
        "Front desk \u{2713}",
        &[1, 2, 3],
    ));
    let printer = device.printer_announce().unwrap();
    assert_eq!(printer.driver_name, "Contoso PCL6");
    assert_eq!(printer.printer_name, "Front desk \u{2713}");
    assert_eq!(printer.cached_config_data, [1, 2, 3]);
    assert!(printer.is_default());
    assert!(printer.supports_xps());

    let plain = announced(DeviceAnnounceHeader::new_printer_announce(
        8,
        4,
        0,
        "Driver",
        "Back office",
        &[],
    ))
    .printer_announce()
    .unwrap();
    assert!(!plain.is_default());
    assert!(!plain.supports_xps());
}

/// A device list announce of one printer with `device_data`.
fn printer_announce_bytes(device_data: &[u8]) -> Vec<u8> {
    let mut encoded = vec![0x72, 0x44, 0x41, 0x44]; // RDPDR_CTYP_CORE, PAKID_CORE_DEVICELIST_ANNOUNCE
    encoded.extend_from_slice(&1u32.to_le_bytes()); // DeviceCount
    encoded.extend_from_slice(&4u32.to_le_bytes()); // DeviceType: RDPDR_DTYP_PRINT
    encoded.extend_from_slice(&9u32.to_le_bytes()); // DeviceId
    encoded.extend_from_slice(b"PRN1\0\0\0\0"); // PreferredDosName
    encoded.extend_from_slice(&u32::try_from(device_data.len()).unwrap().to_le_bytes());
    encoded.extend_from_slice(device_data);
    encoded
}

fn utf16(value: &str) -> Vec<u8> {
    value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

// oracle: spec MS-RDPEPC 2.2.2.1: with RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII, DriverName is a null-terminated ASCII
// string; PnPName "MUST be ignored on receipt".
// mutant: decoding an ASCII driver name as UTF-16, or reading PnPName as the driver name.
#[test]
fn printer_announce_reads_an_ascii_driver_name_after_the_pnp_name() {
    let pnp = utf16("USB\\VID_0000");
    let driver = b"HP LaserJet\0";
    let name = utf16("Lab");
    let mut data = Vec::new();
    data.extend_from_slice(&RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes()); // CodePage
    for length in [pnp.len(), driver.len(), name.len(), 0] {
        data.extend_from_slice(&u32::try_from(length).unwrap().to_le_bytes());
    }
    data.extend_from_slice(&pnp);
    data.extend_from_slice(driver);
    data.extend_from_slice(&name);

    let printer = announced_bytes(&printer_announce_bytes(&data))
        .printer_announce()
        .unwrap();
    assert_eq!(printer.driver_name, "HP LaserJet");
    assert_eq!(printer.printer_name, "Lab");
}

// oracle: spec MS-RDPEPC 2.2.2.1 field lengths must fit DeviceDataLength; only RDPDR_DTYP_PRINT carries printer data.
// mutant: reading past the device data, or decoding a drive's data as a printer's.
#[test]
fn printer_announce_rejects_short_data_and_other_devices() {
    let mut data = Vec::new();
    data.extend_from_slice(&0u32.to_le_bytes()); // Flags
    data.extend_from_slice(&0u32.to_le_bytes()); // CodePage
    for length in [0u32, 40, 2, 0] {
        data.extend_from_slice(&length.to_le_bytes());
    }
    data.extend_from_slice(&[0, 0]);
    assert!(
        announced_bytes(&printer_announce_bytes(&data))
            .printer_announce()
            .is_err()
    );

    let mut devices = Devices::new();
    devices.add_drive(1, "C".to_owned());
    assert!(announced(devices.clone_inner().remove(0)).printer_announce().is_err());
}

fn printer_server() -> RdpdrServer {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend {
        redirects_printers: true,
        ..TrackingServerBackend::default()
    }));
    handshake_to_active(&mut server);
    let announce = encode_vec(&RdpdrPdu::ClientDeviceListAnnounce(ClientDeviceListAnnounce {
        device_list: vec![DeviceAnnounceHeader::new_printer_announce(
            5,
            1,
            RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT,
            "Driver",
            "Printer",
            &[],
        )],
    }))
    .unwrap();
    server.process(&announce).unwrap();
    server
}

// oracle: spec MS-RDPEPC 2.2.2.2 (Component RDPDR_CTYP_PRN 0x5052, PacketId PAKID_PRN_USING_XPS 0x5543, PrinterId,
// Flags), 3.3.5.1.2 (sent before any write), and 2.2.2.7 (an IRP_MJ_CREATE whose PathLength is 0).
// mutant: sending the XPS switch after the create or for non-XPS jobs, or naming a path.
#[test]
fn printer_create_switches_to_xps_before_opening_a_pathless_job() {
    let mut server = printer_server();
    let request = server
        .drive_request(RdpdrServerMessage::PrinterCreate {
            device_id: 5,
            xps: true,
        })
        .unwrap();
    assert_eq!(request.messages.len(), 2);
    let switch = request.messages[0].encode_unframed_pdu().unwrap();
    assert_eq!(&switch[..4], &[0x52, 0x50, 0x43, 0x55]);
    assert_eq!(read_u32(&switch[4..]), 5);
    assert_eq!(switch.len(), 12);

    let create = request.messages[1].encode_unframed_pdu().unwrap();
    assert_eq!(&create[..4], &[0x72, 0x44, 0x52, 0x49]); // RDPDR_CTYP_CORE, PAKID_CORE_DEVICE_IOREQUEST
    assert_eq!(read_u32(&create[4..]), 5); // DeviceId
    assert_eq!(read_u32(&create[16..]), 0); // MajorFunction: IRP_MJ_CREATE
    assert_eq!(completion_id_of(&request.messages[1]), request.completion_id);
    assert_eq!(create.len(), 4 + 20 + 32);
    assert_eq!(read_u32(&create[create.len() - 4..]), 0); // PathLength

    let plain = server
        .drive_request(RdpdrServerMessage::PrinterCreate {
            device_id: 5,
            xps: false,
        })
        .unwrap();
    assert_eq!(plain.messages.len(), 1);
    assert_eq!(
        &plain.messages[0].encode_unframed_pdu().unwrap()[..4],
        &[0x72, 0x44, 0x52, 0x49]
    );
}

// oracle: spec MS-RDPEPC 2.2.2.10 and its example 4.1.10: the printer create response is the 16-byte completion
// header and a 4-byte FileId, without DR_CREATE_RSP's Information, which Windows clients skip for printers
// (MS-RDPEFS 2.2.1.5.1, note 7).
// mutant: requiring Information, which ends the connection on a Windows client's response; or dropping the completion
// instead of handing it to the backend.
#[test]
fn printer_create_completion_reaches_the_backend() {
    let mut server = printer_server();
    let request = server
        .drive_request(RdpdrServerMessage::PrinterCreate {
            device_id: 5,
            xps: true,
        })
        .unwrap();
    let mut completion = vec![0x72, 0x44, 0x43, 0x49]; // RDPDR_CTYP_CORE, PAKID_CORE_DEVICE_IOCOMPLETION
    completion.extend_from_slice(&5u32.to_le_bytes()); // DeviceId
    completion.extend_from_slice(&request.completion_id.to_le_bytes()); // CompletionId
    completion.extend_from_slice(&0u32.to_le_bytes()); // IoStatus: STATUS_SUCCESS
    completion.extend_from_slice(&3u32.to_le_bytes()); // FileId
    assert!(server.process(&completion).unwrap().is_empty());
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["create"]
    );
}

// oracle: spec MS-RDPEFS 2.2.1.5.1: Information may be skipped only when IoStatus is STATUS_SUCCESS.
// mutant: accepting a failed create response that ends at its FileId.
#[test]
fn failed_create_completion_still_needs_its_information() {
    let mut server = printer_server();
    let request = server
        .drive_request(RdpdrServerMessage::PrinterCreate {
            device_id: 5,
            xps: true,
        })
        .unwrap();
    let mut completion = vec![0x72, 0x44, 0x43, 0x49];
    completion.extend_from_slice(&5u32.to_le_bytes());
    completion.extend_from_slice(&request.completion_id.to_le_bytes());
    completion.extend_from_slice(&0xC000_0022u32.to_le_bytes()); // IoStatus: STATUS_ACCESS_DENIED
    completion.extend_from_slice(&0u32.to_le_bytes());
    assert!(server.process(&completion).is_err());
}
