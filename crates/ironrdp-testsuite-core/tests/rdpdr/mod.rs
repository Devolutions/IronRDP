mod port;

use core::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use ironrdp_core::{DecodeErrorKind, ReadCursor, WriteCursor, encode_vec, impl_as_any};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    AnyIoCtlCode, Boolean, Capabilities, CapabilityMessage, ClientDeviceListAnnounce, ClientDeviceListRemove,
    ClientDriveLockControlResponse, ClientDriveNotifyChangeDirectoryResponse, ClientDriveQueryDirectoryResponse,
    ClientDriveQueryInformationResponse, ClientDriveQuerySecurityResponse, ClientDriveQueryVolumeInformationResponse,
    ClientDriveSetInformationResponse, ClientDriveSetSecurityResponse, ClientNameRequest, ClientNameRequestUnicodeFlag,
    CoreCapability, CoreCapabilityKind, CreateDisposition, CreateOptions, DEFAULT_PRINTER_DRIVER_NAME, DesiredAccess,
    DeviceAnnounceHeader, DeviceCloseRequest, DeviceCloseResponse, DeviceControlRequest, DeviceControlResponse,
    DeviceCreateRequest, DeviceCreateResponse, DeviceFlushBuffersRequest, DeviceFlushBuffersResponse, DeviceIoRequest,
    DeviceIoResponse, DeviceReadRequest, DeviceReadResponse, DeviceType, DeviceWriteRequest, DeviceWriteResponse,
    Devices, FileAllocationInformation, FileAttributeTagInformation, FileAttributes, FileBasicInformation,
    FileBothDirectoryInformation, FileDirectoryInformation, FileEndOfFileInformation, FileFsSizeInformation,
    FileFullDirectoryInformation, FileInformationClass, FileInformationClassLevel, FileNamesInformation,
    FileStandardInformation, FileSystemInformationClass, FileSystemInformationClassLevel, Information, LockOperation,
    MajorFunction, MinorFunction, NtStatus, PRINTER_CAPABILITY_VERSION_01, RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER,
    RDPDR_PRINTER_ANNOUNCE_FLAG_NETWORKPRINTER, RdpLockInfo, SecurityInformation, ServerDeviceAnnounceResponse,
    ServerDriveIoRequest, ServerDriveLockControlRequest, ServerDriveNotifyChangeDirectoryRequest,
    ServerDriveQueryDirectoryRequest, ServerDriveQueryInformationRequest, ServerDriveQuerySecurityRequest,
    ServerDriveQueryVolumeInformationRequest, ServerDriveSetInformationRequest, ServerDriveSetSecurityRequest,
    ServerDriveSetVolumeInformationRequest, SharedAccess, VERSION_MINOR_RDP51, VersionAndIdPdu, VersionAndIdPduKind,
};
use ironrdp_rdpdr::pdu::esc::{ReturnCode, ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::server::{NoopRdpdrServerBackend, RdpdrServer, RdpdrServerBackend, RdpdrServerMessage};
use ironrdp_rdpdr::{NoopRdpdrBackend, Rdpdr, RdpdrBackend};
use rstest::rstest;

mod printer;
mod server_printer;

/// Encodes via a plain `Vec<u8>` buffer for the server-side types in this file, which have
/// their own inherent `encode`/`size` rather than implementing the crate-wide `Encode` trait
/// (their `decode` takes caller-supplied context `encode_vec` above has no way to provide).
fn encode_to_vec(size: usize, f: impl FnOnce(&mut WriteCursor<'_>) -> ironrdp_core::EncodeResult<()>) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    f(&mut WriteCursor::new(&mut buf)).unwrap();
    buf
}
use ironrdp_svc::{StaticVirtualChannel, SvcMessage, SvcProcessor as _};

#[derive(Debug, Default)]
struct ResetTrackingRdpdrBackend {
    lifecycle: Vec<&'static str>,
}

impl_as_any!(ResetTrackingRdpdrBackend);

impl RdpdrBackend for ResetTrackingRdpdrBackend {
    fn reset(&mut self) -> PduResult<()> {
        self.lifecycle.push("reset");
        Ok(())
    }

    fn restore_drive(&mut self, _device_id: u32) -> PduResult<()> {
        self.lifecycle.push("restore_drive");
        Ok(())
    }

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
}

fn read_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes[..2].try_into().unwrap())
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

fn read_u32_as_usize(bytes: &[u8]) -> usize {
    usize::try_from(read_u32(bytes)).expect("u32 fits in usize on supported targets")
}

fn ntstatus_at(bytes: &[u8], offset: usize) -> NtStatus {
    NtStatus::from(read_u32(&bytes[offset..]))
}

fn utf16le_to_string(bytes: &[u8]) -> String {
    assert_eq!(bytes.len() % 2, 0, "UTF-16LE buffers must be even length");
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16(&units).expect("round-trip UTF-16LE decode")
}

fn encoded_printer_announce(device: DeviceAnnounceHeader) -> Vec<u8> {
    encode_vec(&RdpdrPdu::ClientDeviceListAnnounce(ClientDeviceListAnnounce {
        device_list: vec![device],
    }))
    .unwrap()
}

fn encoded_server_client_id_confirm(client_id: u32) -> Vec<u8> {
    encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
        version_major: 1,
        version_minor: 12,
        client_id,
        kind: VersionAndIdPduKind::ServerClientIdConfirm,
    }))
    .unwrap()
}

// oracle: spec MS-RDPEFS §2.2.2.9
fn assert_empty_device_announce(messages: &[SvcMessage]) {
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].encode_unframed_pdu().unwrap(),
        [0x72, 0x44, 0x41, 0x44, 0, 0, 0, 0]
    );
}

fn encoded_server_client_id_confirm_with_minor(version_minor: u16, client_id: u32) -> Vec<u8> {
    encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
        version_major: 1,
        version_minor,
        client_id,
        kind: VersionAndIdPduKind::ServerClientIdConfirm,
    }))
    .unwrap()
}

fn announce_client_id(rdpdr: &mut Rdpdr, version_minor: u16) -> u32 {
    let responses = rdpdr
        .process(
            &encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                version_major: 1,
                version_minor,
                client_id: 0x1234,
                kind: VersionAndIdPduKind::ServerAnnounceRequest,
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(responses.len(), 2);

    let encoded = responses[0].encode_unframed_pdu().unwrap();
    read_u32(&encoded[8..])
}

fn encoded_printer_device_io_request(major_function: MajorFunction) -> Vec<u8> {
    encode_vec(&RdpdrPdu::DeviceIoRequest(DeviceIoRequest {
        device_id: 42,
        file_id: 1,
        completion_id: 0x100,
        major_function,
        minor_function: MinorFunction::from(0),
    }))
    .unwrap()
}

fn encoded_printer_device_control_request() -> Vec<u8> {
    encoded_printer_device_control_request_with_input(&[])
}

fn encoded_printer_device_control_request_with_input(input: &[u8]) -> Vec<u8> {
    encoded_device_control_request(
        encoded_printer_device_io_request(MajorFunction::DeviceControl),
        0,
        0,
        input,
    )
}

fn encoded_device_control_request(
    mut encoded_header: Vec<u8>,
    output_buffer_length: u32,
    io_control_code: u32,
    input: &[u8],
) -> Vec<u8> {
    encoded_header.extend_from_slice(&output_buffer_length.to_le_bytes());
    encoded_header.extend_from_slice(&u32::try_from(input.len()).unwrap().to_le_bytes());
    encoded_header.extend_from_slice(&io_control_code.to_le_bytes());
    encoded_header.extend_from_slice(&[0; 20]); // Padding
    encoded_header.extend_from_slice(input);
    encoded_header
}

fn encoded_printer_create_request(path_length: u32) -> Vec<u8> {
    let mut encoded = encoded_printer_device_io_request(MajorFunction::Create);
    encoded.extend_from_slice(&0u32.to_le_bytes()); // DesiredAccess
    encoded.extend_from_slice(&0u64.to_le_bytes()); // AllocationSize
    encoded.extend_from_slice(&0u32.to_le_bytes()); // FileAttributes
    encoded.extend_from_slice(&0u32.to_le_bytes()); // SharedAccess
    encoded.extend_from_slice(&1u32.to_le_bytes()); // CreateDisposition
    encoded.extend_from_slice(&0u32.to_le_bytes()); // CreateOptions
    encoded.extend_from_slice(&path_length.to_le_bytes());
    encoded
}

fn encoded_printer_write_request(length: u32) -> Vec<u8> {
    let mut encoded = encoded_printer_device_io_request(MajorFunction::Write);
    encoded.extend_from_slice(&length.to_le_bytes());
    encoded
}

fn negotiate_printer_capability(rdpdr: &mut Rdpdr) {
    let server_capability = RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: vec![CapabilityMessage::new_general(0), CapabilityMessage::new_printer()],
        kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
    });
    assert_eq!(
        rdpdr.process(&encode_vec(&server_capability).unwrap()).unwrap().len(),
        1
    );
}

fn acknowledge_printer(rdpdr: &mut Rdpdr, result_code: NtStatus) {
    let client_id = announce_client_id(rdpdr, 12);
    negotiate_printer_capability(rdpdr);
    assert_empty_device_announce(&rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap());
    assert_eq!(
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap())
            .unwrap()
            .len(),
        1
    );
    let responses = rdpdr
        .process(
            &encode_vec(&RdpdrPdu::ServerDeviceAnnounceResponse(ServerDeviceAnnounceResponse {
                device_id: 42,
                result_code,
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(responses.is_empty());
}

fn announced_devices(message: &SvcMessage) -> Vec<(u32, DeviceType)> {
    let encoded = message.encode_unframed_pdu().unwrap();
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x41, 0x44]); // RDPDR + DEVICELIST_ANNOUNCE

    let mut offset = 4;
    let device_count = read_u32_as_usize(&encoded[offset..]);
    offset += 4;

    let mut devices = Vec::with_capacity(device_count);
    for _ in 0..device_count {
        let device_type = DeviceType::try_from(read_u32(&encoded[offset..])).unwrap();
        offset += 4;

        let device_id = read_u32(&encoded[offset..]);
        offset += 4;

        offset += 8; // PreferredDosName

        let device_data_length = read_u32_as_usize(&encoded[offset..]);
        offset += 4 + device_data_length;

        devices.push((device_id, device_type));
    }

    assert_eq!(offset, encoded.len());
    devices
}

fn printer_device_data(encoded: &[u8]) -> &[u8] {
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x41, 0x44]); // RDPDR + DEVICELIST_ANNOUNCE

    let mut offset = 4;
    assert_eq!(read_u32(&encoded[offset..]), 1);
    offset += 4;

    assert_eq!(read_u32(&encoded[offset..]), u32::from(DeviceType::Print));
    offset += 4;

    assert_eq!(read_u32(&encoded[offset..]), 42);
    offset += 4;

    assert_eq!(&encoded[offset..offset + 8], b"PRN1\0\0\0\0");
    offset += 8;

    let device_data_length = read_u32_as_usize(&encoded[offset..]);
    offset += 4;

    let body = &encoded[offset..offset + device_data_length];
    assert_eq!(offset + device_data_length, encoded.len());
    body
}

/// Announces one drive named `drive_name` through the handshake and returns the encoded device list announce.
fn encoded_drive_announce(drive_name: &str) -> Vec<u8> {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned())
        .with_drives(Some(vec![(42, drive_name.to_owned())]));
    let client_id = announce_client_id(&mut rdpdr, 12);
    assert_empty_device_announce(&rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap());
    let responses = rdpdr.process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap()).unwrap();
    assert_eq!(responses.len(), 1);
    responses[0].encode_unframed_pdu().unwrap()
}

/// The DeviceData of the single drive in an encoded device list announce.
fn drive_device_data(encoded: &[u8]) -> &[u8] {
    let device_data_length = read_u32_as_usize(&encoded[24..]);
    assert_eq!(28 + device_data_length, encoded.len());
    &encoded[28..28 + device_data_length]
}

#[test]
fn printer_capability_wire_layout() {
    let mut caps = Capabilities::new();
    caps.add_printer();

    let pdu = RdpdrPdu::CoreCapability(CoreCapability::new_response(caps.clone_inner()));
    let encoded = encode_vec(&pdu).unwrap();

    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x50, 0x43]); // RDPDR + CLIENT_CAPABILITY
    assert_eq!(read_u16(&encoded[4..]), 2);

    let general_cap_offset = 8;
    assert_eq!(read_u16(&encoded[general_cap_offset..]), 0x0001);
    let general_cap_length = usize::from(read_u16(&encoded[general_cap_offset + 2..]));
    assert_eq!(general_cap_length, 44);
    assert_eq!(read_u32(&encoded[general_cap_offset + 4..]), 0x0000_0002);
    assert_eq!(read_u32(&encoded[general_cap_offset + general_cap_length - 4..]), 0);

    let printer_cap_offset = general_cap_offset + general_cap_length;
    assert_eq!(read_u16(&encoded[printer_cap_offset..]), 0x0002);
    assert_eq!(read_u16(&encoded[printer_cap_offset + 2..]), 8);
    assert_eq!(
        read_u32(&encoded[printer_cap_offset + 4..]),
        PRINTER_CAPABILITY_VERSION_01
    );
    assert_eq!(printer_cap_offset + 8, encoded.len());
}

#[test]
fn printer_announce_body_layout_matches_freerdp_postscript_defaults() {
    let encoded = encoded_printer_announce(DeviceAnnounceHeader::new_printer(42, "PrintMe".to_owned()));
    let body = printer_device_data(&encoded);

    assert!(body.len() >= 24);

    let flags = read_u32(&body[0..]);
    let code_page = read_u32(&body[4..]);
    let pnp_name_len = read_u32_as_usize(&body[8..]);
    let driver_name_len = read_u32_as_usize(&body[12..]);
    let print_name_len = read_u32_as_usize(&body[16..]);
    let cached_fields_len = read_u32_as_usize(&body[20..]);

    assert_eq!(
        flags,
        RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER | RDPDR_PRINTER_ANNOUNCE_FLAG_NETWORKPRINTER
    );
    assert_eq!(code_page, 0);
    assert_eq!(pnp_name_len, 0);
    assert_eq!(cached_fields_len, 0);

    let mut offset = 24;
    let pnp_bytes = &body[offset..offset + pnp_name_len];
    offset += pnp_name_len;
    let driver_bytes = &body[offset..offset + driver_name_len];
    offset += driver_name_len;
    let print_bytes = &body[offset..offset + print_name_len];
    offset += print_name_len;

    assert_eq!(offset, body.len());
    assert_eq!(utf16le_to_string(pnp_bytes), "");
    assert_eq!(utf16le_to_string(driver_bytes), DEFAULT_PRINTER_DRIVER_NAME);
    assert_eq!(utf16le_to_string(print_bytes), "PrintMe");
}

#[test]
fn printer_capability_is_not_echoed_when_server_does_not_advertise_it() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    let server_capability = RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: vec![CapabilityMessage::new_general(0)],
        kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
    });

    let responses = rdpdr.process(&encode_vec(&server_capability).unwrap()).unwrap();
    assert_eq!(responses.len(), 1);

    let encoded = responses[0].encode_unframed_pdu().unwrap();
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x50, 0x43]); // RDPDR + CLIENT_CAPABILITY
    assert_eq!(read_u16(&encoded[4..]), 1);
}

#[test]
fn printer_announce_respects_explicit_driver() {
    let encoded = encoded_printer_announce(DeviceAnnounceHeader::new_printer_with_driver(
        42,
        "PDF Printer".to_owned(),
        "Microsoft Print To PDF".to_owned(),
    ));
    let body = printer_device_data(&encoded);

    let pnp_name_len = read_u32_as_usize(&body[8..]);
    let driver_name_len = read_u32_as_usize(&body[12..]);
    let driver_bytes = &body[24 + pnp_name_len..24 + pnp_name_len + driver_name_len];

    assert_eq!(utf16le_to_string(driver_bytes), "Microsoft Print To PDF");
}

#[test]
fn filesystem_drive_announce_encodes_the_name_as_8_bit_characters_and_a_valid_dos_name() {
    let encoded = encoded_drive_announce("share \u{1F4C1}");
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x41, 0x44]); // RDPDR + DEVICELIST_ANNOUNCE
    assert_eq!(read_u32(&encoded[4..]), 1);
    assert_eq!(read_u32(&encoded[8..]), u32::from(DeviceType::Filesystem));
    assert_eq!(read_u32(&encoded[12..]), 42);
    assert_eq!(&encoded[16..24], b"share \0\0");

    let device_data = drive_device_data(&encoded);
    // oracle: regression #2075 - Windows reads the name in DeviceData as 8-bit characters, so ASCII goes as its bytes.
    assert_eq!(&device_data[..5], b"share");
    // oracle: mutant the space dropped, or replaced with '_' as FreeRDP's drive_register_drive_path does.
    assert_eq!(device_data[5], b' ');
    // oracle: reference FreeRDP/FreeRDP@bf217a504e54cc719880c228e82353382cd7d4fa:channels/drive/client/drive_main.c -
    // drive_register_drive_path copies every byte of the UTF-8 name other than : < > " / \ | and space unchanged and
    // ends DeviceData with a NUL, so U+1F4C1 goes as F0 9F 93 81 (a mutant writes it as UTF-16 or '_').
    assert_eq!(&device_data[6..], b"\xF0\x9F\x93\x81\0");
}

#[test]
fn filesystem_drive_announce_writes_a_name_outside_ascii_as_utf8() {
    // oracle: reference FreeRDP/FreeRDP@bf217a504e54cc719880c228e82353382cd7d4fa:channels/drive/client/drive_main.c -
    // drive_register_drive_path copies every byte of the UTF-8 name other than : < > " / \ | and space unchanged into
    // DeviceData; Windows Server 2025 accepts that drive and lists it as "їжачок on <client>", and refuses the same
    // name sent as UTF-16 with STATUS_UNSUCCESSFUL.
    let encoded = encoded_drive_announce("\u{457}\u{436}\u{430}\u{447}\u{43e}\u{43a}"); // "їжачок"
    // oracle: mutant the name replaced with underscores, which Windows lists as "______", or written as UTF-16.
    assert_eq!(
        drive_device_data(&encoded),
        [
            0xD1, 0x97, 0xD0, 0xB6, 0xD0, 0xB0, 0xD1, 0x87, 0xD0, 0xBE, 0xD0, 0xBA, 0x00
        ]
    );
    // oracle: spec MS-RDPEFS §2.2.1.3 - PreferredDosName is an 8-byte, null-terminated ASCII field.
    let preferred_dos_name = &encoded[16..24];
    assert!(preferred_dos_name.is_ascii());
    assert!(preferred_dos_name.contains(&0));
    // oracle: mutant the PreferredDosName fallback for a name with no ASCII prefix changed from "DRIVE".
    assert_eq!(preferred_dos_name, b"DRIVE\0\0\0");
}

#[test]
fn filesystem_drive_announce_replaces_only_the_bytes_a_drive_name_may_not_carry_and_keeps_the_rest() {
    use proptest::prelude::*;

    proptest!(|(name in any::<String>())| {
        assert_drive_name_bytes(&name);
    });
}

/// Checks, byte by byte, the DeviceData a drive named `name` is announced with.
///
/// A function rather than a block in the `proptest!` closure because the macro stringifies its body, and the `§` in
/// the oracle markers below would then be a non-ASCII literal that `clippy::non_ascii_literal` rejects.
fn assert_drive_name_bytes(name: &str) {
    let encoded = encoded_drive_announce(name);
    let device_data = drive_device_data(&encoded);
    let (terminator, body) = device_data
        .split_last()
        .expect("DeviceData holds at least the NUL terminator");
    // oracle: spec MS-RDPEFS §2.2.3.1 - the drive name in DeviceData is null-terminated.
    assert_eq!(*terminator, 0);
    // oracle: reference FreeRDP/FreeRDP@bf217a504e54cc719880c228e82353382cd7d4fa:channels/drive/client/drive_main.c -
    // drive_register_drive_path writes one DeviceData byte for each byte of the name (a mutant drops, re-encodes or
    // adds characters).
    assert_eq!(body.len(), name.len());
    for (i, (&sent, &original)) in body.iter().zip(name.as_bytes()).enumerate() {
        if b"<>\"/\\|".contains(&original) {
            // oracle: reference FreeRDP/FreeRDP@bf217a504e54cc719880c228e82353382cd7d4fa:channels/drive/client/drive_main.c
            // - drive_register_drive_path writes '_' in DeviceData for <, >, ", /, \ and |, the characters
            // MS-RDPEFS §2.2.1.3 forbids in a device name.
            assert_eq!(sent, b'_', "byte {i} of {name:?}");
        } else if original == 0 {
            // oracle: mutant a NUL inside the name kept, which ends DeviceData early for a server reading up to the
            // first NUL. A FreeRDP drive path is a C string and never holds one, so no reference decides this.
            assert_eq!(sent, b'_', "byte {i} of {name:?}");
        } else if original == b':' && i + 1 != name.len() {
            // oracle: mutant a colon kept before the end of the name, where MS-RDPEFS §2.2.1.3 allows a colon in a
            // device name only as its last character.
            assert_eq!(sent, b'_', "byte {i} of {name:?}");
        } else if original == b' ' || original == b':' {
            // oracle: mutant a space, or a colon that ends the name, replaced. FreeRDP's drive_register_drive_path
            // replaces both with '_'; this implementation keeps them, so FreeRDP does not decide these bytes.
            assert_eq!(sent, original, "byte {i} of {name:?}");
        } else {
            // oracle: reference FreeRDP/FreeRDP@bf217a504e54cc719880c228e82353382cd7d4fa:channels/drive/client/drive_main.c
            // - drive_register_drive_path copies every other byte of the UTF-8 name unchanged, so a character outside
            // ASCII arrives as its UTF-8 bytes (a mutant drops, re-encodes or replaces it).
            assert_eq!(sent, original, "byte {i} of {name:?}");
        }
    }
}

#[test]
fn filesystem_drive_announce_replaces_characters_a_device_name_may_not_contain() {
    // oracle: reference FreeRDP/FreeRDP@dae0390a42ab271fa07a35979dfcd5671f83a949:channels/drive/client/drive_main.c -
    // drive_register_drive_path writes '_' for <, >, ", /, \, | and : in DeviceData.
    assert_eq!(
        drive_device_data(&encoded_drive_announce(r#"a<b>c"d/e\f|g:h"#)),
        b"a_b_c_d_e_f_g_h\0"
    );
}

#[test]
fn announced_drive_name_replaces_characters_a_device_name_may_not_contain() {
    // The announce tests above reach this rule only through `new_drive`; this pins the public function that callers
    // such as the FFI duplicate-name check use directly.
    // oracle: reference FreeRDP/FreeRDP@dae0390a42ab271fa07a35979dfcd5671f83a949:channels/drive/client/drive_main.c -
    // drive_register_drive_path writes '_' in DeviceData for <, >, ", /, \, | and :; MS-RDPEFS §2.2.1.3 lists the
    // first six as invalid in PreferredDosName and allows a colon there only at its end.
    assert_eq!(
        DeviceAnnounceHeader::announced_drive_name(r#"a<b>c"d/e\f|g:h"#),
        "a_b_c_d_e_f_g_h"
    );
    // oracle: mutant a NUL kept, which ends DeviceData early.
    assert_eq!(DeviceAnnounceHeader::announced_drive_name("a\0b"), "a_b");
}

#[test]
fn announced_drive_name_keeps_a_trailing_colon() {
    // oracle: mutant the trailing colon replaced with '_', which Windows shows as `\\tsclient\C_` rather than
    // `\\tsclient\C`.
    assert_eq!(DeviceAnnounceHeader::announced_drive_name("C:"), "C:");
}

#[test]
fn filesystem_drive_announce_keeps_a_trailing_colon() {
    // oracle: mutant the trailing colon replaced with '_', which Windows shows as `\\tsclient\C_` rather than
    // `\\tsclient\C`.
    assert_eq!(drive_device_data(&encoded_drive_announce("C:")), b"C:\0");
}

#[test]
fn filesystem_drive_announce_replaces_an_embedded_nul() {
    let encoded = encoded_drive_announce("a\0b");
    let device_data = drive_device_data(&encoded);
    // oracle: spec MS-RDPEFS §2.2.3.1 - the name in DeviceData is null-terminated, so a NUL inside it would end it
    // early.
    assert!(!device_data[..device_data.len() - 1].contains(&0));
    // oracle: mutant the NUL dropped instead of replaced.
    assert_eq!(device_data, b"a_b\0");
}

#[test]
fn server_announce_reopens_post_logon_drive_announcements() {
    let mut rdpdr =
        Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_drives(Some(vec![(42, "share".to_owned())]));

    let client_id = announce_client_id(&mut rdpdr, 12);
    assert_empty_device_announce(&rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap());
    let responses = rdpdr.process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap()).unwrap();
    assert_eq!(announced_devices(&responses[0]), vec![(42, DeviceType::Filesystem)]);

    let client_id = announce_client_id(&mut rdpdr, 12);
    assert_empty_device_announce(&rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap());
    let responses = rdpdr.process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap()).unwrap();
    assert_eq!(announced_devices(&responses[0]), vec![(42, DeviceType::Filesystem)]);
}

#[test]
fn server_announce_resets_backend_before_restoring_drives() {
    let mut rdpdr = Rdpdr::new(Box::new(ResetTrackingRdpdrBackend::default()), "IronRDP".to_owned())
        .with_drives(Some(vec![(42, "share".to_owned())]));

    announce_client_id(&mut rdpdr, 12);

    assert_eq!(
        rdpdr.downcast_backend::<ResetTrackingRdpdrBackend>().unwrap().lifecycle,
        ["reset", "restore_drive"]
    );
}

#[test]
fn client_announce_reply_uses_minor_version_13() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned());

    let responses = rdpdr
        .process(
            &encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                version_major: 1,
                version_minor: 12,
                client_id: 0x1234,
                kind: VersionAndIdPduKind::ServerAnnounceRequest,
            }))
            .unwrap(),
        )
        .unwrap();

    let encoded = responses[0].encode_unframed_pdu().unwrap();
    assert_eq!(read_u16(&encoded[4..]), 1);
    assert_eq!(read_u16(&encoded[6..]), 13);
}

// oracle: spec MS-RDPEFS §3.1.3 step 4 and §2.2.2.9
#[test]
fn client_id_confirm_with_no_devices_sends_an_empty_device_announce() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned());
    let client_id = announce_client_id(&mut rdpdr, 12);
    let capability = RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: vec![CapabilityMessage::new_general(0)],
        kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
    });
    let capabilities = rdpdr.process(&encode_vec(&capability).unwrap()).unwrap();
    assert_eq!(capabilities.len(), 1);
    let response: RdpdrPdu = ironrdp_core::decode(&capabilities[0].encode_unframed_pdu().unwrap()).unwrap();
    assert!(matches!(
        response,
        RdpdrPdu::CoreCapability(CoreCapability {
            kind: CoreCapabilityKind::ClientCoreCapabilityResponse,
            ..
        })
    ));

    let announce = rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap();
    assert_empty_device_announce(&announce);
    assert!(
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn version_and_id_pdu_decode_client_announce_reply_tags_the_reply_not_the_confirm() {
    let original = VersionAndIdPdu {
        version_major: 1,
        version_minor: 13,
        client_id: 0x1234,
        // The value written by encode() doesn't depend on kind: it's only a decode-side tag.
        kind: VersionAndIdPduKind::ClientAnnounceReply,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));

    let decoded = VersionAndIdPdu::decode_client_announce_reply(&mut ReadCursor::new(&encoded)).unwrap();

    assert_eq!(decoded.kind, VersionAndIdPduKind::ClientAnnounceReply);
    assert_eq!(decoded.version_major, original.version_major);
    assert_eq!(decoded.version_minor, original.version_minor);
    assert_eq!(decoded.client_id, original.client_id);
}

#[test]
fn devices_add_printer_appends_printer_entry() {
    let mut devices = Devices::new();
    assert!(devices.add_printer(9, "Lobby Printer".to_owned()));

    assert_eq!(devices.for_device_type(9).unwrap(), DeviceType::Print);
}

#[test]
fn printer_device_announce_is_deferred_until_user_loggedon() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());

    let client_id = announce_client_id(&mut rdpdr, 12);
    negotiate_printer_capability(&mut rdpdr);
    assert_empty_device_announce(&rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap());

    let responses = rdpdr.process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap()).unwrap();
    assert_eq!(responses.len(), 1);

    assert_eq!(announced_devices(&responses[0]), vec![(42, DeviceType::Print)]);

    assert!(
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn smartcard_device_announce_remains_pre_logon() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned())
        .with_smartcard(1)
        .with_printer(42, "PrintMe".to_owned());

    let client_id = announce_client_id(&mut rdpdr, 12);
    negotiate_printer_capability(&mut rdpdr);
    let responses = rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap();
    assert_eq!(responses.len(), 1);

    assert_eq!(announced_devices(&responses[0]), vec![(1, DeviceType::Smartcard)]);

    let responses = rdpdr.process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap()).unwrap();
    assert_eq!(responses.len(), 1);

    assert_eq!(announced_devices(&responses[0]), vec![(42, DeviceType::Print)]);
}

fn encoded_smartcard_establish_context_request(output_buffer_length: u32) -> Vec<u8> {
    let header = encode_vec(&RdpdrPdu::DeviceIoRequest(DeviceIoRequest {
        device_id: 1,
        file_id: 0,
        completion_id: 0x200,
        major_function: MajorFunction::DeviceControl,
        minor_function: MinorFunction::from(0),
    }))
    .unwrap();
    // EstablishContext_Call { dwScope: SCARD_SCOPE_USER } in an MS-RPCE type serialization stream.
    let input = [
        [0x01, 0x10, 0x08, 0x00, 0xCC, 0xCC, 0xCC, 0xCC], // Common type header
        [0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // Private header, 8-byte object buffer
        [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // dwScope + alignment padding
    ]
    .concat();
    // SCARD_IOCTL_ESTABLISHCONTEXT
    encoded_device_control_request(header, output_buffer_length, 0x0009_0014, &input)
}

#[test]
fn noop_backend_completes_smartcard_calls_with_no_service() {
    const SCARD_E_NO_SERVICE: u32 = 0x8010_001D;

    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_smartcard(1);

    let responses = rdpdr
        .process(&encoded_smartcard_establish_context_request(2048))
        .unwrap();
    assert_eq!(responses.len(), 1);

    let encoded = responses[0].encode_unframed_pdu().unwrap();
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x43, 0x49]); // RDPDR + DEVICE_IOCOMPLETION
    assert_eq!(read_u32(&encoded[8..]), 0x200); // CompletionId
    assert_eq!(ntstatus_at(&encoded, 12), NtStatus::SUCCESS);
    // OutputBuffer holds EstablishContext_Return after the 16-byte MS-RPCE headers.
    assert_eq!(read_u32_as_usize(&encoded[16..]), encoded.len() - 20);
    assert_eq!(read_u32(&encoded[36..]), SCARD_E_NO_SERVICE);
    // MS-RDPESC 2.2.3: the context is zero (cbContext 0, NULL pbContext) on failure.
    assert_eq!(&encoded[40..48], &[0; 8]);
}

#[test]
fn smartcard_error_response_rejects_calls_without_return_structure() {
    let req = DeviceControlRequest {
        header: DeviceIoRequest {
            device_id: 1,
            file_id: 0,
            completion_id: 0x300,
            major_function: MajorFunction::DeviceControl,
            minor_function: MinorFunction::from(0),
        },
        output_buffer_length: 2048,
        input_buffer_length: 0,
        io_control_code: ScardIoCtlCode::GetStatusChangeW,
    };

    let response = ScardCall::Unsupported.error_response(req, ReturnCode::NoService);

    let encoded = encode_vec(&RdpdrPdu::DeviceControlResponse(response)).unwrap();
    assert_eq!(ntstatus_at(&encoded, 12), NtStatus::UNSUCCESSFUL);
    assert_eq!(read_u32(&encoded[16..]), 0); // OutputBufferLength
}

// oracle: spec MS-RDPESC §2.2.2.30 defines ScardAccessStartedEvent_Call as a 4-byte Unused field.
#[test]
fn smartcard_access_started_event_call_rejects_truncated_unused_field() {
    for len in 0..4 {
        let e =
            ScardCall::decode(ScardIoCtlCode::AccessStartedEvent, &mut ReadCursor::new(&[0; 3][..len])).unwrap_err();
        assert!(matches!(e.kind(), DecodeErrorKind::NotEnoughBytes { .. }), "{e:?}");
    }
}

#[test]
fn smartcard_error_responses_zero_every_field_but_return_code() {
    use ironrdp_rdpdr::pdu::esc::{
        CardProtocol, ConnectCall, ConnectCommon, ControlCall, GetAttribCall, GetReaderIconCall, GetStatusChangeCall,
        ReadCacheCall, ReadCacheCommon, ReconnectCall, SCardIORequest, ScardContext, ScardHandle, TransmitCall,
    };

    const SCARD_E_NO_SERVICE: u32 = 0x8010_001D;

    let handle = ScardHandle::new(ScardContext::new(7), 9);
    let calls = [
        (
            ScardIoCtlCode::ConnectW,
            ScardCall::ConnectCall(ConnectCall {
                reader: "Reader".to_owned(),
                common: ConnectCommon {
                    context: ScardContext::new(7),
                    share_mode: 2,
                    preferred_protocols: CardProtocol::SCARD_PROTOCOL_T1,
                },
            }),
        ),
        (
            ScardIoCtlCode::Reconnect,
            ScardCall::ReconnectCall(ReconnectCall {
                handle,
                share_mode: 2,
                preferred_protocols: CardProtocol::SCARD_PROTOCOL_T1,
                initialization: 0,
            }),
        ),
        (
            ScardIoCtlCode::Transmit,
            ScardCall::TransmitCall(TransmitCall {
                handle,
                send_pci: SCardIORequest {
                    protocol: CardProtocol::SCARD_PROTOCOL_T1,
                    extra_bytes_length: 0,
                    extra_bytes: Vec::new(),
                },
                send_length: 1,
                send_buffer: vec![0],
                recv_pci: None,
                recv_buffer_is_null: false,
                recv_length: 258,
            }),
        ),
        (
            ScardIoCtlCode::Control,
            ScardCall::ControlCall(ControlCall {
                handle,
                control_code: 1,
                in_buffer: Vec::new(),
                out_buffer_is_null: false,
                out_buffer_size: 64,
            }),
        ),
        (
            ScardIoCtlCode::GetAttrib,
            ScardCall::GetAttribCall(GetAttribCall {
                handle,
                attr_id: 1,
                attr_is_null: false,
                attr_length: 64,
            }),
        ),
        (
            ScardIoCtlCode::ReadCacheW,
            ScardCall::ReadCacheCall(ReadCacheCall {
                lookup_name: "Cache".to_owned(),
                common: ReadCacheCommon {
                    context: ScardContext::new(7),
                    card_uuid: vec![0; 16],
                    freshness_counter: 0,
                    data_is_null: false,
                    data_len: 64,
                },
            }),
        ),
        (
            ScardIoCtlCode::GetStatusChangeW,
            ScardCall::GetStatusChangeCall(GetStatusChangeCall {
                context: ScardContext::new(7),
                timeout: 0,
                states_ptr_length: 0,
                states_ptr: 0,
                states_length: 0,
                states: Vec::new(),
            }),
        ),
        (
            ScardIoCtlCode::GetReaderIcon,
            ScardCall::GetReaderIconCall(GetReaderIconCall {
                context: ScardContext::new(7),
                reader_name: "Reader".to_owned(),
            }),
        ),
    ];

    for (io_control_code, call) in calls {
        let req = DeviceControlRequest {
            header: DeviceIoRequest {
                device_id: 1,
                file_id: 0,
                completion_id: 0x400,
                major_function: MajorFunction::DeviceControl,
                minor_function: MinorFunction::from(0),
            },
            output_buffer_length: 2048,
            input_buffer_length: 0,
            io_control_code,
        };

        let response = call.error_response(req, ReturnCode::NoService);

        let encoded = encode_vec(&RdpdrPdu::DeviceControlResponse(response)).unwrap();
        assert_eq!(ntstatus_at(&encoded, 12), NtStatus::SUCCESS, "{io_control_code:?}");
        // The return structure starts after the 16-byte MS-RPCE headers.
        assert_eq!(read_u32(&encoded[36..]), SCARD_E_NO_SERVICE, "{io_control_code:?}");
        assert!(
            encoded[40..].iter().all(|&byte| byte == 0),
            "{io_control_code:?}: nonzero field in {:02x?}",
            &encoded[40..]
        );
    }
}

#[test]
fn noop_backend_reports_small_smartcard_output_buffer() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_smartcard(1);

    let responses = rdpdr.process(&encoded_smartcard_establish_context_request(0)).unwrap();
    assert_eq!(responses.len(), 1);

    let encoded = responses[0].encode_unframed_pdu().unwrap();
    assert_eq!(ntstatus_at(&encoded, 12), NtStatus::BUFFER_TOO_SMALL);
    assert_eq!(read_u32(&encoded[16..]), 0); // OutputBufferLength
}

#[test]
fn rdp51_client_id_confirm_announces_all_devices_pre_logon() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned())
        .with_smartcard(1)
        .with_printer(42, "PrintMe".to_owned());

    let client_id = announce_client_id(&mut rdpdr, VERSION_MINOR_RDP51);
    negotiate_printer_capability(&mut rdpdr);
    let responses = rdpdr
        .process(&encoded_server_client_id_confirm_with_minor(
            VERSION_MINOR_RDP51,
            client_id,
        ))
        .unwrap();
    assert_eq!(responses.len(), 1);

    assert_eq!(
        announced_devices(&responses[0]),
        vec![(1, DeviceType::Smartcard), (42, DeviceType::Print)]
    );

    assert!(
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn printer_is_not_announced_without_server_printer_capability() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    let client_id = announce_client_id(&mut rdpdr, 12);
    let server_capability = RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: vec![CapabilityMessage::new_general(0)],
        kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
    });
    rdpdr.process(&encode_vec(&server_capability).unwrap()).unwrap();
    assert_empty_device_announce(&rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap());
    assert!(
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn printer_device_control_is_completed_with_empty_success_response() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    acknowledge_printer(&mut rdpdr, NtStatus::SUCCESS);

    let responses = rdpdr.process(&encoded_printer_device_control_request()).unwrap();
    assert_eq!(responses.len(), 1);

    let encoded = responses[0].encode_unframed_pdu().unwrap();
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x43, 0x49]); // RDPDR + DEVICE_IOCOMPLETION
    assert_eq!(ntstatus_at(&encoded, 12), NtStatus::SUCCESS);
    assert_eq!(read_u32(&encoded[16..]), 0); // OutputBufferLength
}

#[test]
fn printer_device_control_consumes_declared_input_before_trailing_check() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    acknowledge_printer(&mut rdpdr, NtStatus::SUCCESS);

    let responses = rdpdr
        .process(&encoded_printer_device_control_request_with_input(&[1, 2, 3]))
        .unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        ntstatus_at(&responses[0].encode_unframed_pdu().unwrap(), 12),
        NtStatus::SUCCESS
    );
}

#[test]
fn unsupported_printer_irp_is_completed_by_svc_processor() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    acknowledge_printer(&mut rdpdr, NtStatus::SUCCESS);

    let responses = rdpdr
        .process(&encoded_printer_device_io_request(MajorFunction::Read))
        .unwrap();
    assert_eq!(responses.len(), 1);

    let encoded = responses[0].encode_unframed_pdu().unwrap();
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x43, 0x49]); // RDPDR + DEVICE_IOCOMPLETION
    assert_eq!(ntstatus_at(&encoded, 12), NtStatus::NOT_SUPPORTED);
}

#[test]
fn printer_irp_is_ignored_before_announcement_acknowledgement() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());

    assert!(
        rdpdr
            .process(&encoded_printer_device_io_request(MajorFunction::Read))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn printer_irp_before_the_announcement_response_is_completed() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    let client_id = announce_client_id(&mut rdpdr, 12);
    negotiate_printer_capability(&mut rdpdr);
    rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap();
    assert_eq!(
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap())
            .unwrap()
            .len(),
        1
    );

    // Windows can send the first IRP just before the response accepting the printer.
    let responses = rdpdr
        .process(&encoded_printer_device_io_request(MajorFunction::Read))
        .unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        ntstatus_at(&responses[0].encode_unframed_pdu().unwrap(), 12),
        NtStatus::NOT_SUPPORTED
    );

    // A create would start a print job that a rejection could leave behind, so it fails without
    // reaching the backend, whose default answer is NOT_SUPPORTED.
    let responses = rdpdr.process(&encoded_printer_create_request(0)).unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        ntstatus_at(&responses[0].encode_unframed_pdu().unwrap(), 12),
        NtStatus::UNSUCCESSFUL
    );
}

#[test]
fn printer_create_after_the_announcement_response_reaches_the_backend() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    acknowledge_printer(&mut rdpdr, NtStatus::SUCCESS);

    let responses = rdpdr.process(&encoded_printer_create_request(0)).unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        ntstatus_at(&responses[0].encode_unframed_pdu().unwrap(), 12),
        NtStatus::NOT_SUPPORTED
    );
}

#[test]
fn printer_irp_is_ignored_after_server_rejection() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    acknowledge_printer(&mut rdpdr, NtStatus::NOT_SUPPORTED);

    assert!(
        rdpdr
            .process(&encoded_printer_device_io_request(MajorFunction::Read))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn printer_create_rejects_nonzero_wire_path_length_before_decoding_path() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    acknowledge_printer(&mut rdpdr, NtStatus::SUCCESS);

    let responses = rdpdr.process(&encoded_printer_create_request(2)).unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        ntstatus_at(&responses[0].encode_unframed_pdu().unwrap(), 12),
        NtStatus::INVALID_PARAMETER
    );
}

#[test]
fn printer_write_rejects_oversized_length_before_allocating_payload() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    acknowledge_printer(&mut rdpdr, NtStatus::SUCCESS);

    let responses = rdpdr
        .process(&encoded_printer_write_request(16 * 1024 * 1024 + 1))
        .unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        ntstatus_at(&responses[0].encode_unframed_pdu().unwrap(), 12),
        NtStatus::INVALID_PARAMETER
    );
}

#[test]
fn printer_cache_pdu_with_an_unknown_event_fails_the_channel() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_printer(42, "PrintMe".to_owned());
    let pdu = [0x72, 0x44, 0x43, 0x50, 1, 2, 3, 4]; // RDPDR + PAKID_PRN_CACHE_DATA + unknown EventId

    assert!(rdpdr.process(&pdu).is_err());
}

fn acknowledged_drive() -> Rdpdr {
    let mut rdpdr =
        Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned()).with_drives(Some(vec![(42, "share".to_owned())]));

    let client_id = announce_client_id(&mut rdpdr, 12);
    assert_empty_device_announce(&rdpdr.process(&encoded_server_client_id_confirm(client_id)).unwrap());
    let responses = rdpdr.process(&encode_vec(&RdpdrPdu::UserLoggedon).unwrap()).unwrap();
    assert_eq!(announced_devices(&responses[0]), vec![(42, DeviceType::Filesystem)]);
    assert!(
        rdpdr
            .process(
                &encode_vec(&RdpdrPdu::ServerDeviceAnnounceResponse(ServerDeviceAnnounceResponse {
                    device_id: 42,
                    result_code: NtStatus::SUCCESS,
                }))
                .unwrap(),
            )
            .unwrap()
            .is_empty()
    );

    rdpdr
}

fn encoded_drive_device_io_request(major_function: MajorFunction, minor_function: MinorFunction) -> Vec<u8> {
    encode_vec(&RdpdrPdu::DeviceIoRequest(DeviceIoRequest {
        device_id: 42,
        file_id: 1,
        completion_id: 0x100,
        major_function,
        minor_function,
    }))
    .unwrap()
}

/// Encodes a request laid out as FsInformationClass, Length, Padding (24 bytes), Buffer, as the
/// query volume information, set volume information and set information requests are.
fn encoded_drive_information_request(major_function: MajorFunction, class: u32, buffer: &[u8]) -> Vec<u8> {
    let mut encoded = encoded_drive_device_io_request(major_function, MinorFunction::from(0));
    encoded.extend_from_slice(&class.to_le_bytes());
    encoded.extend_from_slice(&u32::try_from(buffer.len()).unwrap().to_le_bytes());
    encoded.extend_from_slice(&[0; 24]); // Padding
    encoded.extend_from_slice(buffer);
    encoded
}

/// Encodes a query directory request for `class` with an initial query on `*`.
fn encoded_drive_query_directory_request(class: u32) -> Vec<u8> {
    let path = [b'*', 0, 0, 0];
    let mut encoded =
        encoded_drive_device_io_request(MajorFunction::DirectoryControl, MinorFunction::IRP_MN_QUERY_DIRECTORY);
    encoded.extend_from_slice(&class.to_le_bytes());
    encoded.push(1); // InitialQuery
    encoded.extend_from_slice(&u32::try_from(path.len()).unwrap().to_le_bytes());
    encoded.extend_from_slice(&[0; 23]); // Padding
    encoded.extend_from_slice(&path);
    encoded
}

/// Processes `request` and returns the single encoded completion, after checking that it
/// answers the request and carries `status`.
fn single_drive_completion(rdpdr: &mut Rdpdr, request: &[u8], status: NtStatus) -> Vec<u8> {
    let responses = rdpdr.process(request).unwrap();
    assert_eq!(responses.len(), 1);

    let encoded = responses[0].encode_unframed_pdu().unwrap();
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x43, 0x49]); // RDPDR + DEVICE_IOCOMPLETION
    assert_eq!(read_u32(&encoded[4..]), 42); // DeviceId
    assert_eq!(read_u32(&encoded[8..]), 0x100); // CompletionId
    assert_eq!(ntstatus_at(&encoded, 12), status);
    encoded
}

#[test]
fn drive_set_volume_information_is_completed_as_not_supported() {
    let mut rdpdr = acknowledged_drive();
    // FileFsLabelInformation: VolumeLabelLength, VolumeLabel ("LB")
    let label = [4, 0, 0, 0, b'L', 0, b'B', 0];
    let request = encoded_drive_information_request(MajorFunction::SetVolumeInformation, 0x02, &label);

    let encoded = single_drive_completion(&mut rdpdr, &request, NtStatus::NOT_SUPPORTED);
    assert_eq!(encoded.len(), 20);
    assert_eq!(read_u32(&encoded[16..]), 8); // Length echoes the request

    // VolumeLabelLength runs past the buffer
    let request = encoded_drive_information_request(MajorFunction::SetVolumeInformation, 0x02, &[8, 0, 0, 0, b'L', 0]);
    let encoded = single_drive_completion(&mut rdpdr, &request, NtStatus::NOT_SUPPORTED);
    assert_eq!(read_u32(&encoded[16..]), 6);

    // FileFsObjectIdInformation, outside the one class the request MUST contain
    let request = encoded_drive_information_request(MajorFunction::SetVolumeInformation, 8, &[0; 4]);
    let encoded = single_drive_completion(&mut rdpdr, &request, NtStatus::NOT_SUPPORTED);
    assert_eq!(read_u32(&encoded[16..]), 4);
}

#[test]
fn drive_irps_with_supported_classes_still_reach_the_backend() {
    fn assert_reaches_backend(rdpdr: &mut Rdpdr, request: &[u8]) {
        let error = rdpdr.process(request).unwrap_err();
        assert!(
            error.to_string().contains("noop RDPDR backend"),
            "expected the backend to reject the request, got: {error}"
        );
    }

    let mut rdpdr = acknowledged_drive();

    // FileFsSizeInformation
    let request = encoded_drive_information_request(MajorFunction::QueryVolumeInformation, 3, &[]);
    assert_reaches_backend(&mut rdpdr, &request);

    // FileEndOfFileInformation: EndOfFile
    let request = encoded_drive_information_request(MajorFunction::SetInformation, 20, &[0; 8]);
    assert_reaches_backend(&mut rdpdr, &request);

    let request = encoded_drive_query_directory_request(3); // FileBothDirectoryInformation
    assert_reaches_backend(&mut rdpdr, &request);
}

#[test]
fn drive_set_information_with_unsupported_class_is_completed_as_not_supported() {
    let mut rdpdr = acknowledged_drive();
    // FilePositionInformation: CurrentByteOffset
    let request = encoded_drive_information_request(MajorFunction::SetInformation, 14, &[0; 8]);

    let encoded = single_drive_completion(&mut rdpdr, &request, NtStatus::NOT_SUPPORTED);
    assert_eq!(encoded.len(), 20);
    assert_eq!(read_u32(&encoded[16..]), 8); // Length echoes the request
}

#[test]
fn drive_query_volume_information_with_unsupported_class_is_completed_as_not_supported() {
    let mut rdpdr = acknowledged_drive();
    // FileFsControlInformation
    let request = encoded_drive_information_request(MajorFunction::QueryVolumeInformation, 6, &[]);

    let encoded = single_drive_completion(&mut rdpdr, &request, NtStatus::NOT_SUPPORTED);
    assert_eq!(encoded.len(), 20);
    assert_eq!(read_u32(&encoded[16..]), 0); // Length
}

#[test]
fn drive_query_directory_with_unsupported_class_is_completed_as_not_supported() {
    let mut rdpdr = acknowledged_drive();
    let request = encoded_drive_query_directory_request(37); // FileIdBothDirectoryInformation

    let encoded = single_drive_completion(&mut rdpdr, &request, NtStatus::NOT_SUPPORTED);
    assert_eq!(encoded.len(), 21);
    assert_eq!(read_u32(&encoded[16..]), 0); // Length, followed by one byte of padding
}

#[test]
fn drive_directory_control_with_unknown_minor_function_is_completed_as_unsuccessful() {
    let mut rdpdr = acknowledged_drive();
    let request = encoded_drive_device_io_request(MajorFunction::DirectoryControl, MinorFunction::from(0x99));

    let encoded = single_drive_completion(&mut rdpdr, &request, NtStatus::UNSUCCESSFUL);
    assert_eq!(encoded.len(), 16); // Header-only DR_DEVICE_IOCOMPLETION
}

/// Encodes a Device I/O Request header for the acknowledged drive with any MajorFunction value,
/// including ones `MajorFunction` cannot represent.
fn encoded_raw_drive_device_io_request(device_id: u32, major_function: u32) -> Vec<u8> {
    let mut encoded = vec![0x72, 0x44, 0x52, 0x49]; // RDPDR + DEVICE_IOREQUEST
    encoded.extend_from_slice(&device_id.to_le_bytes()); // DeviceId
    encoded.extend_from_slice(&1u32.to_le_bytes()); // FileId
    encoded.extend_from_slice(&0x100u32.to_le_bytes()); // CompletionId
    encoded.extend_from_slice(&major_function.to_le_bytes()); // MajorFunction
    encoded.extend_from_slice(&0u32.to_le_bytes()); // MinorFunction
    encoded
}

// oracle: regression #2781
// oracle: spec MS-RDPEFS §3.1.5.2 - a MajorFunction not described by the protocol SHOULD be completed with
// STATUS_UNSUCCESSFUL.
#[rstest]
#[case::shutdown(0x10)]
#[case::cleanup(0x12)]
#[case::outside_the_irp_range(0xdead_beef)]
fn drive_irp_with_unknown_major_function_is_completed_as_unsuccessful(#[case] major_function: u32) {
    let mut rdpdr = acknowledged_drive();
    let mut request = encoded_raw_drive_device_io_request(42, major_function);
    request.extend_from_slice(&[0xAA; 7]); // A body the protocol does not describe

    let encoded = single_drive_completion(&mut rdpdr, &request, NtStatus::UNSUCCESSFUL);
    assert_eq!(encoded.len(), 16); // Header-only DR_DEVICE_IOCOMPLETION

    // The channel keeps serving the drive.
    let mut request = encoded_drive_device_io_request(MajorFunction::Close, MinorFunction::from(0));
    request.extend_from_slice(&[0; 32]); // Padding
    let error = rdpdr.process(&request).unwrap_err();
    assert!(
        error.to_string().contains("noop RDPDR backend"),
        "expected the backend to receive the close, got: {error}"
    );
}

// oracle: spec MS-RDPEFS §3.1.5.2 - a request for a DeviceId that was not announced SHOULD be ignored.
#[test]
fn irp_with_unknown_major_function_for_an_unannounced_device_is_ignored() {
    let mut rdpdr = acknowledged_drive();
    let request = encoded_raw_drive_device_io_request(7, 0x10);

    assert!(rdpdr.process(&request).unwrap().is_empty());
}

#[test]
fn device_io_request_with_unknown_major_function_cut_short_is_still_a_decode_error() {
    let mut rdpdr = acknowledged_drive();
    let mut request = encoded_raw_drive_device_io_request(42, 0x10);
    request.pop();

    assert!(rdpdr.process(&request).is_err());
}

#[test]
fn malformed_unsupported_drive_irps_are_still_decode_errors() {
    let mut rdpdr = acknowledged_drive();

    let mut request = encoded_drive_information_request(MajorFunction::SetVolumeInformation, 0x02, &[0; 4]);
    request.pop();
    assert!(rdpdr.process(&request).is_err());

    let mut request = encoded_drive_information_request(MajorFunction::SetInformation, 14, &[0; 8]);
    request.truncate(request.len() - 9);
    assert!(rdpdr.process(&request).is_err());

    let mut request = encoded_drive_information_request(MajorFunction::QueryVolumeInformation, 6, &[]);
    request.pop();
    assert!(rdpdr.process(&request).is_err());

    // Trailing data after the declared buffer
    let mut request = encoded_drive_information_request(MajorFunction::SetVolumeInformation, 0x02, &[0; 4]);
    request.push(0);
    assert!(rdpdr.process(&request).is_err());

    let mut request = encoded_drive_information_request(MajorFunction::SetInformation, 14, &[0; 8]);
    request.push(0);
    assert!(rdpdr.process(&request).is_err());
}

// ─── Server-side decode / encode round-trips ──────────────────────────────
//
// The tests above exercise the existing client-side `Rdpdr` processor. These cover the new
// server-side PDU codec surface: decode() on what a client sends (responses, device lists,
// name/capability requests) and encode() on what a server sends (I/O requests). Each type is
// round-tripped through its own encode/decode rather than through `RdpdrPdu`, except where the
// dispatch itself (`RdpdrPdu::decode` / `RdpdrPdu::decode_io_completion`) is what's under test.

fn some_device_io_response() -> DeviceIoResponse {
    DeviceIoResponse {
        device_id: 7,
        completion_id: 99,
        io_status: NtStatus::SUCCESS,
    }
}

#[test]
fn client_name_request_round_trips_ascii_and_unicode() {
    for (kind, name) in [
        (ClientNameRequestUnicodeFlag::Ascii, "workstation1"),
        (ClientNameRequestUnicodeFlag::Unicode, "\u{5DE5}\u{4F5C}\u{7AD9}"),
    ] {
        let original = ClientNameRequest::new(name.to_owned(), kind);
        let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
        let decoded = ClientNameRequest::decode(&mut ReadCursor::new(&encoded)).unwrap();
        assert_eq!(decoded, original);
    }
}

#[test]
fn core_capability_decodes_both_server_and_client_packet_ids() {
    let response = RdpdrPdu::CoreCapability(CoreCapability::new_response(vec![CapabilityMessage::new_general(0)]));
    let encoded = encode_vec(&response).unwrap();
    let RdpdrPdu::CoreCapability(decoded) = ironrdp_core::decode(&encoded).unwrap() else {
        panic!("expected CoreCapability");
    };
    assert_eq!(decoded.kind, CoreCapabilityKind::ClientCoreCapabilityResponse);
    assert_eq!(decoded.capabilities.len(), 1);
}

// oracle: spec MS-RDPEFS §3.2.5.1.7, §3.2.5.1.8
#[test]
fn client_with_drives_and_smartcard_returns_both_capabilities() {
    let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "IronRDP".to_owned())
        .with_drives(Some(vec![(1, "Shared".to_owned())]))
        .with_smartcard(42);
    announce_client_id(&mut rdpdr, 12);
    let server_capabilities = RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: vec![
            CapabilityMessage::new_general(1),
            CapabilityMessage::new_drive(),
            CapabilityMessage::new_smartcard(),
        ],
        kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
    });

    let responses = rdpdr.process(&encode_vec(&server_capabilities).unwrap()).unwrap();

    assert_eq!(responses.len(), 1);
    let response = responses[0].encode_unframed_pdu().unwrap();
    let RdpdrPdu::CoreCapability(response) = ironrdp_core::decode::<RdpdrPdu>(&response).unwrap() else {
        panic!("expected client core capability response");
    };
    assert_eq!(response.kind, CoreCapabilityKind::ClientCoreCapabilityResponse);
    assert!(response.capabilities.contains(&CapabilityMessage::new_drive()));
    assert!(response.capabilities.contains(&CapabilityMessage::new_smartcard()));
}

#[test]
fn client_device_list_announce_round_trips() {
    let original = ClientDeviceListAnnounce {
        device_list: vec![
            DeviceAnnounceHeader::new_smartcard(1),
            DeviceAnnounceHeader::new_printer(2, "Lobby".to_owned()),
        ],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDeviceListAnnounce::decode(&mut ReadCursor::new(&encoded)).unwrap();

    assert_eq!(decoded.device_list.len(), 2);
    assert_eq!(decoded.device_list[0].device_id(), 1);
    assert_eq!(decoded.device_list[0].preferred_dos_name(), "SCARD");
    assert_eq!(decoded.device_list[1].device_id(), 2);
}

#[test]
fn client_device_list_remove_round_trips() {
    let original = ClientDeviceListRemove {
        device_list: vec![1, 2, 3],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDeviceListRemove::decode(&mut ReadCursor::new(&encoded)).unwrap();
    assert_eq!(decoded, original);
}

#[test]
fn device_create_response_round_trips() {
    let original = DeviceCreateResponse {
        device_io_reply: some_device_io_response(),
        file_id: 5,
        information: Information::file_opened(),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded =
        DeviceCreateResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded[12..])).unwrap();
    assert_eq!(decoded.file_id, original.file_id);
    assert_eq!(decoded.information, original.information);
}

#[test]
fn device_read_response_round_trips() {
    let original = DeviceReadResponse {
        device_io_reply: some_device_io_response(),
        read_data: b"hello, drive".to_vec(),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = DeviceReadResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded[12..])).unwrap();
    assert_eq!(decoded.read_data, original.read_data);
}

#[test]
fn device_write_response_round_trips() {
    let original = DeviceWriteResponse {
        device_io_reply: some_device_io_response(),
        length: 4096,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = DeviceWriteResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded[12..])).unwrap();
    assert_eq!(decoded.length, original.length);
}

#[test]
fn device_control_response_decodes_output_buffer_as_raw_bytes() {
    // DeviceControlResponse::new's output_buffer is a generic rpce::Encode trait object with no
    // decode counterpart (see DeviceControlResponse::decode's doc comment), so this constructs
    // the wire bytes directly rather than round-tripping through encode().
    let mut encoded = Vec::new();
    encoded.extend_from_slice(&4u32.to_le_bytes()); // OutputBufferLength
    encoded.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);

    let decoded = DeviceControlResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded)).unwrap();
    let output_buffer = decoded.output_buffer.expect("non-empty output buffer");
    assert_eq!(output_buffer.size(), 4);

    // Re-encoding the decoded raw buffer must reproduce the exact bytes read.
    let re_encoded = encode_to_vec(output_buffer.size(), |dst| output_buffer.encode(dst));
    assert_eq!(re_encoded, [0xAA, 0xBB, 0xCC, 0xDD]);
}

#[test]
fn device_control_response_decodes_empty_output_buffer() {
    let encoded = 0u32.to_le_bytes();
    let decoded = DeviceControlResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded)).unwrap();
    assert!(decoded.output_buffer.is_none());
}

#[test]
fn client_drive_query_information_response_round_trips_basic_class() {
    let original = ClientDriveQueryInformationResponse {
        device_io_response: some_device_io_response(),
        buffer: Some(FileInformationClass::Basic(FileBasicInformation {
            creation_time: 1,
            last_access_time: 2,
            last_write_time: 3,
            change_time: 4,
            file_attributes: FileAttributes::empty(),
        })),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryInformationResponse::decode_for_class(
        FileInformationClassLevel::FILE_BASIC_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.buffer, original.buffer);
}

#[test]
fn client_drive_query_information_response_round_trips_standard_class() {
    let original = ClientDriveQueryInformationResponse {
        device_io_response: some_device_io_response(),
        buffer: Some(FileInformationClass::Standard(FileStandardInformation {
            allocation_size: 4096,
            end_of_file: 1234,
            number_of_links: 1,
            delete_pending: Boolean::False,
            directory: Boolean::True,
        })),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryInformationResponse::decode_for_class(
        FileInformationClassLevel::FILE_STANDARD_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.buffer, original.buffer);
}

#[test]
fn client_drive_query_information_response_round_trips_attribute_tag_class() {
    let original = ClientDriveQueryInformationResponse {
        device_io_response: some_device_io_response(),
        buffer: Some(FileInformationClass::AttributeTag(FileAttributeTagInformation {
            file_attributes: FileAttributes::FILE_ATTRIBUTE_DIRECTORY,
            reparse_tag: 0,
        })),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryInformationResponse::decode_for_class(
        FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.buffer, original.buffer);
}

#[test]
fn client_drive_query_information_response_round_trips_no_buffer() {
    let original = ClientDriveQueryInformationResponse {
        device_io_response: some_device_io_response(),
        buffer: None,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryInformationResponse::decode_for_class(
        FileInformationClassLevel::FILE_BASIC_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert!(decoded.buffer.is_none());
}

#[test]
fn client_drive_query_directory_response_round_trips_both_directory_class() {
    let original = ClientDriveQueryDirectoryResponse {
        device_io_reply: some_device_io_response(),
        entries: vec![FileInformationClass::BothDirectory(FileBothDirectoryInformation::new(
            10,
            20,
            30,
            40,
            4096,
            FileAttributes::FILE_ATTRIBUTE_ARCHIVE,
            "example.txt".to_owned(),
        ))],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.entries, original.entries);
}

#[test]
fn client_drive_query_directory_response_round_trips_full_directory_class() {
    let original = ClientDriveQueryDirectoryResponse {
        device_io_reply: some_device_io_response(),
        entries: vec![FileInformationClass::FullDirectory(FileFullDirectoryInformation::new(
            10,
            20,
            30,
            40,
            4096,
            FileAttributes::FILE_ATTRIBUTE_ARCHIVE,
            "example.txt".to_owned(),
        ))],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.entries, original.entries);
}

#[test]
fn client_drive_query_directory_response_round_trips_directory_class() {
    let original = ClientDriveQueryDirectoryResponse {
        device_io_reply: some_device_io_response(),
        entries: vec![FileInformationClass::Directory(FileDirectoryInformation::new(
            10,
            20,
            30,
            40,
            4096,
            FileAttributes::FILE_ATTRIBUTE_ARCHIVE,
            "example.txt".to_owned(),
        ))],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.entries, original.entries);
}

#[test]
fn client_drive_query_directory_response_round_trips_names_class() {
    let original = ClientDriveQueryDirectoryResponse {
        device_io_reply: some_device_io_response(),
        entries: vec![FileInformationClass::Names(FileNamesInformation::new(
            "example.txt".to_owned(),
        ))],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_NAMES_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.entries, original.entries);
}

#[test]
fn client_drive_query_security_response_round_trips() {
    let original = ClientDriveQuerySecurityResponse {
        device_io_response: some_device_io_response(),
        security_descriptor: Some(vec![1, 2, 3, 4]),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded =
        ClientDriveQuerySecurityResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded[12..]))
            .unwrap();
    assert_eq!(decoded.security_descriptor, original.security_descriptor);
}

#[test]
fn client_drive_set_security_response_round_trips() {
    let set_request = ServerDriveSetSecurityRequest {
        device_io_request: some_device_io_request(MajorFunction::SetSecurity, MinorFunction::from(0)),
        security_information: SecurityInformation::DACL,
        security_descriptor: vec![1, 2, 3, 4, 5, 6],
    };
    let original = ClientDriveSetSecurityResponse::new(&set_request, NtStatus::SUCCESS).unwrap();
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded =
        ClientDriveSetSecurityResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded[12..]))
            .unwrap();
    assert_eq!(decoded.length, original.length);
}

#[test]
fn device_flush_buffers_response_decodes() {
    let decoded = DeviceFlushBuffersResponse::decode(some_device_io_response());
    assert_eq!(decoded.size(), some_device_io_response().size());
}

#[test]
fn device_close_response_round_trips() {
    let original = DeviceCloseResponse {
        device_io_response: some_device_io_response(),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = DeviceCloseResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded[12..])).unwrap();
    assert_eq!(decoded, original);
}

#[test]
fn client_drive_query_directory_response_round_trips_basic_class() {
    let original = ClientDriveQueryDirectoryResponse {
        device_io_reply: some_device_io_response(),
        entries: vec![FileInformationClass::Basic(FileBasicInformation {
            creation_time: 10,
            last_access_time: 20,
            last_write_time: 30,
            change_time: 40,
            file_attributes: FileAttributes::empty(),
        })],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_BASIC_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.entries, original.entries);
}

#[test]
fn client_drive_query_directory_response_round_trips_empty_buffer() {
    let original = ClientDriveQueryDirectoryResponse {
        device_io_reply: some_device_io_response(),
        entries: Vec::new(),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_BASIC_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert!(decoded.entries.is_empty());
}

// oracle: spec MS-FSCC §2.4.10, §2.4.14 and §2.4.8.
// The header explicitly supplies times 1/2/3/4, size 5, allocation 4096, archive attributes and a two-byte name.
fn directory_metadata_wire(next_entry_offset: u32, file_index: u32) -> Vec<u8> {
    let mut wire = Vec::new();
    wire.extend_from_slice(&next_entry_offset.to_le_bytes());
    wire.extend_from_slice(&file_index.to_le_bytes());
    wire.extend_from_slice(&[
        1, 0, 0, 0, 0, 0, 0, 0, // CreationTime
        2, 0, 0, 0, 0, 0, 0, 0, // LastAccessTime
        3, 0, 0, 0, 0, 0, 0, 0, // LastWriteTime
        4, 0, 0, 0, 0, 0, 0, 0, // ChangeTime
        5, 0, 0, 0, 0, 0, 0, 0, // EndOfFile
        0, 16, 0, 0, 0, 0, 0, 0, // AllocationSize
        32, 0, 0, 0, // FileAttributes
        2, 0, 0, 0, // FileNameLength
    ]);
    wire
}

fn directory_response_wire(records: &[u8]) -> Vec<u8> {
    let mut wire = u32::try_from(records.len()).unwrap().to_le_bytes().to_vec();
    wire.extend_from_slice(records);
    wire
}

fn assert_directory_chain_wire(class: FileInformationClassLevel, records: &[u8], expected: Vec<FileInformationClass>) {
    let wire = directory_response_wire(records);
    let mut src = ReadCursor::new(&wire);
    let mut decoded =
        ClientDriveQueryDirectoryResponse::decode_for_class(class, some_device_io_response(), &mut src).unwrap();
    assert_eq!(decoded.entries, expected);
    assert!(src.is_empty());

    // oracle: spec MS-RDPEFS §2.2.3.4.10 and MS-FSCC §2.4 directory chaining.
    // Caller-supplied offsets must not corrupt the chain or force payload cloning.
    for entry in &mut decoded.entries {
        let next_entry_offset = match entry {
            FileInformationClass::Directory(entry) => &mut entry.next_entry_offset,
            FileInformationClass::FullDirectory(entry) => &mut entry.next_entry_offset,
            FileInformationClass::BothDirectory(entry) => &mut entry.next_entry_offset,
            FileInformationClass::Names(entry) => &mut entry.next_entry_offset,
            _ => panic!("expected directory record"),
        };
        *next_entry_offset = u32::MAX;
    }
    let size = decoded.size();
    let mut encoded = vec![0xa5; size];
    let mut dst = WriteCursor::new(&mut encoded);
    decoded.encode(&mut dst).unwrap();
    assert_eq!(dst.pos(), size);
    assert_eq!(&encoded[12..], wire);
}

#[test]
fn directory_chain_preserves_every_name_and_metadata() {
    // oracle: spec MS-FSCC §2.4.10; two 66-byte records, first rounded up to 72 bytes.
    let mut records = directory_metadata_wire(72, 7);
    records.extend_from_slice(&[b'a', 0, 0, 0, 0, 0, 0, 0]);
    records.extend_from_slice(&directory_metadata_wire(0, 9));
    records.extend_from_slice(&[b'b', 0]);
    let expected = [(72, 7, "a"), (0, 9, "b")]
        .into_iter()
        .map(|(next_entry_offset, file_index, name)| {
            FileInformationClass::Directory(FileDirectoryInformation {
                next_entry_offset,
                file_index,
                creation_time: 1,
                last_access_time: 2,
                last_write_time: 3,
                change_time: 4,
                end_of_file: 5,
                allocation_size: 4096,
                file_attributes: FileAttributes::FILE_ATTRIBUTE_ARCHIVE,
                file_name: name.to_owned(),
            })
        })
        .collect();
    assert_directory_chain_wire(
        FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
        &records,
        expected,
    );
}

#[test]
fn full_directory_chain_preserves_every_name_and_metadata() {
    // oracle: spec MS-FSCC §2.4.14; two 70-byte records, first rounded up to 72 bytes.
    let mut records = directory_metadata_wire(72, 7);
    records.extend_from_slice(&[11, 0, 0, 0, b'a', 0, 0, 0]); // EaSize, FileName, Padding
    records.extend_from_slice(&directory_metadata_wire(0, 9));
    records.extend_from_slice(&[13, 0, 0, 0, b'b', 0]);
    let expected = [(72, 7, 11, "a"), (0, 9, 13, "b")]
        .into_iter()
        .map(|(next_entry_offset, file_index, ea_size, name)| {
            FileInformationClass::FullDirectory(FileFullDirectoryInformation {
                next_entry_offset,
                file_index,
                creation_time: 1,
                last_access_time: 2,
                last_write_time: 3,
                change_time: 4,
                end_of_file: 5,
                allocation_size: 4096,
                file_attributes: FileAttributes::FILE_ATTRIBUTE_ARCHIVE,
                ea_size,
                file_name: name.to_owned(),
            })
        })
        .collect();
    assert_directory_chain_wire(
        FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION,
        &records,
        expected,
    );
}

#[test]
fn both_directory_chain_preserves_every_name_and_metadata() {
    // oracle: spec MS-RDPEFS §2.2.3.4.10 and MS-FSCC §2.4.8.
    // oracle: reference FreeRDP/FreeRDP@511444a65e7aa2f537c5e531fa68157a50c1bd4d:channels/drive/client/drive_file.c.
    // RDPEFS omits the reserved byte: 93-byte headers plus two-byte names, rounded to 96 between entries.
    let short_name = [
        b'S', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let mut records = directory_metadata_wire(96, 7);
    records.extend_from_slice(&[11, 0, 0, 0, 2]); // EaSize, ShortNameLength
    records.extend_from_slice(&short_name);
    records.extend_from_slice(&[b'a', 0, 0]); // FileName, Padding
    records.extend_from_slice(&directory_metadata_wire(0, 9));
    records.extend_from_slice(&[13, 0, 0, 0, 2]);
    records.extend_from_slice(&short_name);
    records.extend_from_slice(&[b'b', 0]);
    let expected = [(96, 7, 11, "a"), (0, 9, 13, "b")]
        .into_iter()
        .map(|(next_entry_offset, file_index, ea_size, name)| {
            FileInformationClass::BothDirectory(FileBothDirectoryInformation {
                next_entry_offset,
                file_index,
                creation_time: 1,
                last_access_time: 2,
                last_write_time: 3,
                change_time: 4,
                end_of_file: 5,
                allocation_size: 4096,
                file_attributes: FileAttributes::FILE_ATTRIBUTE_ARCHIVE,
                ea_size,
                short_name_length: 2,
                short_name,
                file_name: name.to_owned(),
            })
        })
        .collect();
    assert_directory_chain_wire(
        FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
        &records,
        expected,
    );
}

#[test]
fn names_chain_preserves_every_name_and_index() {
    // oracle: spec MS-FSCC §2.4.28; a 14-byte record padded to 16, then a 16-byte record.
    let records = [
        16, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 4, 0, 0, 0, 0x34, 0xd8, 0x1e, 0xdd,
    ];
    assert_directory_chain_wire(
        FileInformationClassLevel::FILE_NAMES_INFORMATION,
        &records,
        vec![
            FileInformationClass::Names(FileNamesInformation {
                next_entry_offset: 16,
                file_index: 7,
                file_name: "a".to_owned(),
            }),
            FileInformationClass::Names(FileNamesInformation {
                next_entry_offset: 0,
                file_index: 9,
                file_name: "\u{1d11e}".to_owned(),
            }),
        ],
    );
}

#[test]
fn directory_chain_accepts_nonminimal_nonzero_alignment_padding() {
    // oracle: spec MS-FSCC §2.4.28; NextEntryOffset determines the next aligned entry and padding is ignored.
    let records = [
        24, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0, 0,
        0, 0, 9, 0, 0, 0, 2, 0, 0, 0, b'b', 0, 0xa5, 0xa5,
    ];
    let wire = directory_response_wire(&records);
    let mut src = ReadCursor::new(&wire);
    let decoded = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_NAMES_INFORMATION,
        some_device_io_response(),
        &mut src,
    )
    .unwrap();
    assert_eq!(
        decoded.entries,
        vec![
            FileInformationClass::Names(FileNamesInformation {
                next_entry_offset: 24,
                file_index: 7,
                file_name: "a".to_owned(),
            }),
            FileInformationClass::Names(FileNamesInformation {
                next_entry_offset: 0,
                file_index: 9,
                file_name: "b".to_owned(),
            }),
        ]
    );
    assert!(src.is_empty());
}

#[rstest]
#[case::truncated_record_header(&[0, 0, 0, 0, 7, 0, 0, 0])]
#[case::truncated_name(&[0, 0, 0, 0, 7, 0, 0, 0, 4, 0, 0, 0, b'a', 0])]
#[case::offset_within_record(&[8, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0])]
#[case::offset_within_name(&[
    16, 0, 0, 0, 7, 0, 0, 0, 8, 0, 0, 0, b'a', 0, b'b', 0, b'c', 0, b'd', 0,
])]
#[case::offset_outside_buffer(&[32, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0])]
#[case::offset_at_buffer_end(&[16, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0, 0])]
#[case::unaligned_offset(&[
    14, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0,
    0, 0, 0, 0, 9, 0, 0, 0, 2, 0, 0, 0, b'b', 0,
])]
#[case::truncated_second_record(&[
    16, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0, 0,
    0, 0, 0, 0, 9, 0, 0, 0,
])]
#[case::odd_name_length(&[0, 0, 0, 0, 7, 0, 0, 0, 3, 0, 0, 0, b'a', 0, b'b'])]
#[case::partial_final_alignment(&[0, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0])]
#[case::excess_final_data(&[0, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0, 0, 0])]
#[case::unchained_second_record(&[
    0, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0, 0,
    0, 0, 0, 0, 9, 0, 0, 0, 2, 0, 0, 0, b'b', 0,
])]
fn directory_chain_rejects_malformed_records(#[case] records: &[u8]) {
    // oracle: spec MS-FSCC §2.4.28 and MS-RDPEFS §2.2.3.4.10; offsets and complete names must fit Length.
    let wire = directory_response_wire(records);
    assert!(
        ClientDriveQueryDirectoryResponse::decode_for_class(
            FileInformationClassLevel::FILE_NAMES_INFORMATION,
            some_device_io_response(),
            &mut ReadCursor::new(&wire),
        )
        .is_err()
    );
}

#[test]
fn directory_record_does_not_read_name_from_following_message() {
    // oracle: spec MS-RDPEFS §2.2.3.4.10; Length bounds Buffer, even when more channel data follows.
    let wire = [
        12, 0, 0, 0, // Length excludes the name.
        0, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0x44, 0x72, // Following message, not part of Buffer.
    ];
    let mut src = ReadCursor::new(&wire);
    assert!(
        ClientDriveQueryDirectoryResponse::decode_for_class(
            FileInformationClassLevel::FILE_NAMES_INFORMATION,
            some_device_io_response(),
            &mut src,
        )
        .is_err()
    );
    assert_eq!(src.remaining(), &[b'a', 0, 0x44, 0x72]);
}

#[rstest]
#[case::empty_response(&[0, 0, 0, 0])]
#[case::populated_response(&[14, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0])]
fn directory_response_leaves_following_message_untouched(#[case] response: &[u8]) {
    // oracle: spec MS-RDPEFS §2.2.3.4.10; optional padding must not consume a following message.
    let following = [0x72, 0x44, 0x43, 0x49, 1, 0, 0, 0];
    let mut wire = response.to_vec();
    wire.extend_from_slice(&following);
    let mut src = ReadCursor::new(&wire);
    ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_NAMES_INFORMATION,
        some_device_io_response(),
        &mut src,
    )
    .unwrap();
    assert_eq!(src.remaining(), &following);
}

#[rstest]
#[case::empty_response(&[0, 0, 0, 0, 0xa5])]
#[case::populated_response(&[14, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0xa5])]
fn directory_response_ignores_optional_padding_value(#[case] wire: &[u8]) {
    // oracle: spec MS-RDPEFS §2.2.3.4.10; the optional one-byte field is unused and must be ignored.
    let mut src = ReadCursor::new(wire);
    ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_NAMES_INFORMATION,
        some_device_io_response(),
        &mut src,
    )
    .unwrap();
    assert!(src.is_empty());
}

#[test]
fn directory_response_rejects_truncated_declared_buffer() {
    // oracle: spec MS-RDPEFS §2.2.3.4.10; all Length bytes must be available.
    let wire = [16, 0, 0, 0, 0, 0];
    assert!(
        ClientDriveQueryDirectoryResponse::decode_for_class(
            FileInformationClassLevel::FILE_NAMES_INFORMATION,
            some_device_io_response(),
            &mut ReadCursor::new(&wire),
        )
        .is_err()
    );
}

#[test]
fn directory_response_rejects_trailing_non_directory_data() {
    // oracle: reference FreeRDP/FreeRDP@511444a65e7aa2f537c5e531fa68157a50c1bd4d:channels/drive/client/drive_file.c.
    // A single RDP FileBasicInformation is 36 bytes, not a chain.
    let records = [0; 37];
    let wire = directory_response_wire(&records);
    assert!(
        ClientDriveQueryDirectoryResponse::decode_for_class(
            FileInformationClassLevel::FILE_BASIC_INFORMATION,
            some_device_io_response(),
            &mut ReadCursor::new(&wire),
        )
        .is_err()
    );
}

#[rstest]
#[case::directory(FileInformationClassLevel::FILE_DIRECTORY_INFORMATION, &[0; 63])]
#[case::full_directory(FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION, &[0; 67])]
#[case::both_directory(FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION, &[0; 92])]
#[case::names(FileInformationClassLevel::FILE_NAMES_INFORMATION, &[0; 11])]
fn directory_response_rejects_truncated_class_header(#[case] class: FileInformationClassLevel, #[case] records: &[u8]) {
    // oracle: spec MS-FSCC §2.4 directory classes and the RDP header sizes in FreeRDP serialization.
    // oracle: reference FreeRDP/FreeRDP@511444a65e7aa2f537c5e531fa68157a50c1bd4d:channels/drive/client/drive_file.c.
    let wire = directory_response_wire(records);
    assert!(
        ClientDriveQueryDirectoryResponse::decode_for_class(
            class,
            some_device_io_response(),
            &mut ReadCursor::new(&wire),
        )
        .is_err()
    );
}

#[rstest]
#[case::mixed_classes(vec![
    FileNamesInformation::new("a".to_owned()).into(),
    FileAllocationInformation { allocation_size: 1 }.into(),
])]
#[case::non_directory_chain(vec![
    FileAllocationInformation { allocation_size: 1 }.into(),
    FileAllocationInformation { allocation_size: 2 }.into(),
])]
fn directory_encoder_rejects_nonhomogeneous_directory_chains(#[case] entries: Vec<FileInformationClass>) {
    // oracle: spec MS-RDPEFS §2.2.3.4.10 and MS-FSCC §2.4; chained records share one directory class.
    let response = ClientDriveQueryDirectoryResponse {
        device_io_reply: some_device_io_response(),
        entries,
    };
    let mut encoded = vec![0; response.size()];
    assert!(response.encode(&mut WriteCursor::new(&mut encoded)).is_err());
}

#[rstest]
#[case::odd(1)]
#[case::outside_short_name_buffer(26)]
#[case::negative(255)]
fn directory_response_rejects_invalid_short_name_lengths(#[case] short_name_length: u8) {
    // oracle: spec MS-FSCC §2.4.8; ShortNameLength counts UTF-16 bytes in a 24-byte field and is nonnegative.
    let mut records = directory_metadata_wire(0, 7);
    records.extend_from_slice(&[0, 0, 0, 0, short_name_length]);
    records.extend_from_slice(&[0; 24]);
    records.extend_from_slice(&[b'a', 0]);
    let wire = directory_response_wire(&records);
    assert!(
        ClientDriveQueryDirectoryResponse::decode_for_class(
            FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
            some_device_io_response(),
            &mut ReadCursor::new(&wire),
        )
        .is_err()
    );
}

proptest::proptest! {
    // oracle: property round-trip.
    #[test]
    fn directory_names_round_trip_without_losing_records(
        names in proptest::collection::vec("[a-z\u{e9}\u{1d11e}]{1,12}", 0..24),
    ) {
        let response = ClientDriveQueryDirectoryResponse {
            device_io_reply: some_device_io_response(),
            entries: names
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    FileInformationClass::Names(FileNamesInformation {
                        next_entry_offset: u32::MAX,
                        file_index: u32::try_from(index).unwrap(),
                        file_name: name.clone(),
                    })
                })
                .collect(),
        };
        let mut encoded = vec![0xa5; response.size()];
        let mut dst = WriteCursor::new(&mut encoded);
        response.encode(&mut dst).unwrap();
        proptest::prop_assert_eq!(dst.pos(), response.size());
        let mut src = ReadCursor::new(&encoded[12..]);
        let decoded = ClientDriveQueryDirectoryResponse::decode_for_class(
            FileInformationClassLevel::FILE_NAMES_INFORMATION,
            some_device_io_response(),
            &mut src,
        ).unwrap();
        proptest::prop_assert!(src.is_empty());
        proptest::prop_assert_eq!(decoded.entries.len(), names.len());
        for (index, (entry, name)) in decoded.entries.iter().zip(&names).enumerate() {
            let FileInformationClass::Names(entry) = entry else {
                return Err(proptest::test_runner::TestCaseError::fail("expected names information"));
            };
            proptest::prop_assert_eq!(&entry.file_name, name);
            proptest::prop_assert_eq!(entry.file_index, u32::try_from(index).unwrap());
        }
    }

    // oracle: property round-trip
    #[test]
    fn volume_fields_preserve_units(units in proptest::collection::vec(0..=u16::MAX, 0..100)) {
        // Counted strings normalize trailing NULs but preserve interior ones.
        proptest::prop_assume!(units.last() != Some(&0));
        let bytes: Vec<_> = units.iter().copied().flat_map(u16::to_le_bytes).collect();
        let mut request = vec![0; 36];
        request[0] = 2; // FileFsLabelInformation
        request[4] = u8::try_from(4 + bytes.len()).unwrap();
        request[32] = u8::try_from(bytes.len()).unwrap();
        request.extend_from_slice(&bytes);
        let decoded = ServerDriveSetVolumeInformationRequest::decode(
            some_device_io_request(MajorFunction::SetVolumeInformation, MinorFunction::from(0)),
            &mut ReadCursor::new(&request),
        ).unwrap();
        proptest::prop_assert_eq!(&decoded.volume_label.into_wire_units(), &units);

        for (class, header, offset, terminator) in [
            (FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION, 21, 16, 2),
            (FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION, 16, 12, 0),
        ] {
            // Only the query-volume label ends at the first NUL.
            if terminator != 0 && units.contains(&0) {
                continue;
            }
            let mut wire = vec![0; header];
            wire.extend_from_slice(&bytes);
            wire.resize(wire.len() + terminator, 0);
            wire[0] = u8::try_from(wire.len() - 4).unwrap();
            wire[offset] = u8::try_from(bytes.len() + terminator).unwrap();
            let response = ClientDriveQueryVolumeInformationResponse::decode_for_class(
                class,
                some_device_io_response(),
                &mut ReadCursor::new(&wire),
            ).unwrap();
            let encoded = encode_to_vec(response.size(), |dst| response.encode(dst));
            proptest::prop_assert_eq!(&encoded[12..], wire);
        }
    }
}

#[test]
fn set_volume_label_preserves_a_lone_surrogate() {
    let mut wire = [0; 38];
    wire[0] = 2; // FileFsLabelInformation
    wire[4] = 6; // Length
    wire[32] = 2; // VolumeLabelLength
    wire[36..].copy_from_slice(&0xd800u16.to_le_bytes());
    let decoded = ServerDriveSetVolumeInformationRequest::decode(
        some_device_io_request(MajorFunction::SetVolumeInformation, MinorFunction::from(0)),
        &mut ReadCursor::new(&wire),
    )
    .unwrap();
    // oracle: property round-trip
    assert_eq!(decoded.volume_label.to_wire_units().as_ref(), &[0xd800]);
    // oracle: reference std::char::decode_utf16
    assert!(decoded.volume_label.to_native().is_err());
}

#[test]
fn file_system_name_preserves_a_lone_surrogate() {
    let mut wire = [0; 18];
    wire[0] = 14; // Length of FileFsAttributeInformation
    wire[12] = 2; // FileSystemNameLength
    wire[16..].copy_from_slice(&0xd800u16.to_le_bytes());
    let decoded = ClientDriveQueryVolumeInformationResponse::decode_for_class(
        FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&wire),
    )
    .unwrap();
    let Some(FileSystemInformationClass::FileFsAttributeInformation(info)) = &decoded.buffer else {
        panic!("expected attribute information");
    };
    // oracle: reference std::char::decode_utf16
    assert!(info.file_system_name.to_native().is_err());
    // oracle: property round-trip
    let encoded = encode_to_vec(decoded.size(), |dst| decoded.encode(dst));
    assert_eq!(&encoded[12..], wire);
}

#[test]
fn volume_label_preserves_a_lone_surrogate() {
    let mut wire = [0; 25];
    wire[0] = 21; // Length of FileFsVolumeInformation
    wire[16] = 4; // VolumeLabelLength includes the terminator.
    wire[21..23].copy_from_slice(&0xd800u16.to_le_bytes());
    let decoded = ClientDriveQueryVolumeInformationResponse::decode_for_class(
        FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&wire),
    )
    .unwrap();
    let Some(FileSystemInformationClass::FileFsVolumeInformation(info)) = &decoded.buffer else {
        panic!("expected volume information");
    };
    // oracle: reference std::char::decode_utf16
    assert!(info.volume_label.to_native().is_err());
    // oracle: property round-trip
    let encoded = encode_to_vec(decoded.size(), |dst| decoded.encode(dst));
    assert_eq!(&encoded[12..], wire);
}

#[test]
fn client_drive_query_volume_information_response_round_trips() {
    let original = ClientDriveQueryVolumeInformationResponse {
        device_io_reply: some_device_io_response(),
        buffer: Some(FileSystemInformationClass::from(FileFsSizeInformation {
            total_alloc_units: 1000,
            available_alloc_units: 500,
            sectors_per_alloc_unit: 8,
            bytes_per_sector: 512,
        })),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveQueryVolumeInformationResponse::decode_for_class(
        FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION,
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.buffer, original.buffer);
}

#[test]
fn client_drive_set_information_response_round_trips() {
    let set_request = ServerDriveSetInformationRequest {
        device_io_request: DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::SetInformation,
            minor_function: MinorFunction::from(0),
        },
        set_buffer: FileInformationClass::EndOfFile(FileEndOfFileInformation { end_of_file: 42 }),
    };
    let original = ClientDriveSetInformationResponse::new(&set_request, NtStatus::SUCCESS).unwrap();
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded =
        ClientDriveSetInformationResponse::decode(some_device_io_response(), &mut ReadCursor::new(&encoded[12..]))
            .unwrap();
    // Fields are private; encoding both and comparing bytes is the round-trip check.
    let re_encoded = encode_to_vec(decoded.size(), |dst| decoded.encode(dst));
    assert_eq!(re_encoded[12..], encoded[12..]);
}

#[test]
fn client_drive_notify_change_directory_response_round_trips() {
    let original = ClientDriveNotifyChangeDirectoryResponse::new(
        DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::DirectoryControl,
            minor_function: MinorFunction::IRP_MN_NOTIFY_CHANGE_DIRECTORY,
        },
        NtStatus::SUCCESS,
        vec![9, 9, 9],
    );
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ClientDriveNotifyChangeDirectoryResponse::decode(
        some_device_io_response(),
        &mut ReadCursor::new(&encoded[12..]),
    )
    .unwrap();
    assert_eq!(decoded.buffer, original.buffer);
}

#[test]
fn client_drive_lock_control_response_round_trips() {
    let original = ClientDriveLockControlResponse::new(
        DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::LockControl,
            minor_function: MinorFunction::from(0),
        },
        NtStatus::SUCCESS,
    );
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded =
        ClientDriveLockControlResponse::decode(original.device_io_reply.clone(), &mut ReadCursor::new(&encoded[12..]))
            .unwrap();
    assert_eq!(decoded, original);
}

fn some_device_io_request(major_function: MajorFunction, minor_function: MinorFunction) -> DeviceIoRequest {
    DeviceIoRequest {
        device_id: 1,
        file_id: 2,
        completion_id: 3,
        major_function,
        minor_function,
    }
}

#[test]
fn device_create_request_round_trips() {
    let original = DeviceCreateRequest {
        device_io_request: some_device_io_request(MajorFunction::Create, MinorFunction::from(0)),
        desired_access: DesiredAccess::empty(),
        allocation_size: 0,
        file_attributes: FileAttributes::empty(),
        shared_access: SharedAccess::empty(),
        create_disposition: CreateDisposition::FILE_OPEN,
        create_options: CreateOptions::empty(),
        path: "\\subdir\\file.txt".to_owned(),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveIoRequest::decode(
        some_device_io_request(MajorFunction::Create, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    let ServerDriveIoRequest::ServerCreateDriveRequest(decoded) = decoded else {
        panic!("expected ServerCreateDriveRequest");
    };
    assert_eq!(decoded.path, original.path);
}

#[test]
fn server_drive_query_information_request_round_trips() {
    const WIRE: [u8; 52] = [
        1, 0, 0, 0, // DeviceId
        2, 0, 0, 0, // FileId
        3, 0, 0, 0, // CompletionId
        5, 0, 0, 0, // MajorFunction
        0, 0, 0, 0, // MinorFunction
        4, 0, 0, 0, // FsInformationClass
        0, 0, 0, 0, // Length
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // Padding
    ];
    let original = ServerDriveQueryInformationRequest {
        device_io_request: some_device_io_request(MajorFunction::QueryInformation, MinorFunction::from(0)),
        file_info_class_lvl: FileInformationClassLevel::FILE_BASIC_INFORMATION,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    assert_eq!(encoded, WIRE);
    let mut src = ReadCursor::new(&encoded[20..]);
    let decoded = ServerDriveQueryInformationRequest::decode(
        some_device_io_request(MajorFunction::QueryInformation, MinorFunction::from(0)),
        &mut src,
    )
    .unwrap();
    assert_eq!(decoded.file_info_class_lvl, original.file_info_class_lvl);
    assert!(src.is_empty());
}

#[test]
fn server_drive_query_information_request_consumes_query_buffer() {
    let original = ServerDriveQueryInformationRequest {
        device_io_request: some_device_io_request(MajorFunction::QueryInformation, MinorFunction::from(0)),
        file_info_class_lvl: FileInformationClassLevel::FILE_BASIC_INFORMATION,
    };
    let mut encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    encoded[24..28].copy_from_slice(&3u32.to_le_bytes());
    encoded.extend_from_slice(&[1, 2, 3]);

    let mut src = ReadCursor::new(&encoded[20..]);
    let decoded = ServerDriveQueryInformationRequest::decode(
        some_device_io_request(MajorFunction::QueryInformation, MinorFunction::from(0)),
        &mut src,
    )
    .unwrap();
    assert_eq!(decoded.file_info_class_lvl, original.file_info_class_lvl);
    assert!(src.is_empty());
}

#[test]
fn server_drive_query_information_request_rejects_truncated_fields() {
    let original = ServerDriveQueryInformationRequest {
        device_io_request: some_device_io_request(MajorFunction::QueryInformation, MinorFunction::from(0)),
        file_info_class_lvl: FileInformationClassLevel::FILE_BASIC_INFORMATION,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let request = some_device_io_request(MajorFunction::QueryInformation, MinorFunction::from(0));

    assert!(
        ServerDriveQueryInformationRequest::decode(request.clone(), &mut ReadCursor::new(&encoded[20..51])).is_err()
    );

    let mut missing_query_buffer = encoded;
    missing_query_buffer[24..28].copy_from_slice(&1u32.to_le_bytes());
    assert!(
        ServerDriveQueryInformationRequest::decode(request, &mut ReadCursor::new(&missing_query_buffer[20..])).is_err()
    );
}

#[test]
fn server_drive_query_directory_request_round_trips_with_path() {
    let original = ServerDriveQueryDirectoryRequest {
        device_io_request: some_device_io_request(
            MajorFunction::DirectoryControl,
            MinorFunction::IRP_MN_QUERY_DIRECTORY,
        ),
        file_info_class_lvl: FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
        initial_query: 1,
        path: "*".to_owned(),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveQueryDirectoryRequest::decode(
        some_device_io_request(MajorFunction::DirectoryControl, MinorFunction::IRP_MN_QUERY_DIRECTORY),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.path, original.path);
    assert_eq!(decoded.initial_query, original.initial_query);
}

#[test]
fn server_drive_query_directory_request_round_trips_continuation() {
    let original = ServerDriveQueryDirectoryRequest {
        device_io_request: some_device_io_request(
            MajorFunction::DirectoryControl,
            MinorFunction::IRP_MN_QUERY_DIRECTORY,
        ),
        file_info_class_lvl: FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
        initial_query: 0,
        path: String::new(),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveQueryDirectoryRequest::decode(
        some_device_io_request(MajorFunction::DirectoryControl, MinorFunction::IRP_MN_QUERY_DIRECTORY),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.initial_query, 0);
    assert_eq!(decoded.path, "");
}

#[test]
fn server_drive_query_volume_information_request_round_trips() {
    let original = ServerDriveQueryVolumeInformationRequest {
        device_io_request: some_device_io_request(MajorFunction::QueryVolumeInformation, MinorFunction::from(0)),
        fs_info_class_lvl: FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveQueryVolumeInformationRequest::decode(
        some_device_io_request(MajorFunction::QueryVolumeInformation, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.fs_info_class_lvl, original.fs_info_class_lvl);
}

#[test]
fn server_drive_set_information_request_round_trips() {
    let original = ServerDriveSetInformationRequest {
        device_io_request: some_device_io_request(MajorFunction::SetInformation, MinorFunction::from(0)),
        set_buffer: FileInformationClass::Allocation(FileAllocationInformation { allocation_size: 8192 }),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveSetInformationRequest::decode(
        some_device_io_request(MajorFunction::SetInformation, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.set_buffer, original.set_buffer);
}

#[test]
fn server_drive_notify_change_directory_request_round_trips() {
    let original = ServerDriveNotifyChangeDirectoryRequest {
        device_io_request: some_device_io_request(
            MajorFunction::DirectoryControl,
            MinorFunction::IRP_MN_NOTIFY_CHANGE_DIRECTORY,
        ),
        watch_tree: 1,
        completion_filter: 0x17,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveNotifyChangeDirectoryRequest::decode(
        some_device_io_request(
            MajorFunction::DirectoryControl,
            MinorFunction::IRP_MN_NOTIFY_CHANGE_DIRECTORY,
        ),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.watch_tree, original.watch_tree);
    assert_eq!(decoded.completion_filter, original.completion_filter);
}

#[test]
fn server_drive_query_security_request_round_trips() {
    let original = ServerDriveQuerySecurityRequest {
        device_io_request: some_device_io_request(MajorFunction::QuerySecurity, MinorFunction::from(0)),
        security_information: SecurityInformation::OWNER | SecurityInformation::DACL,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveQuerySecurityRequest::decode(
        some_device_io_request(MajorFunction::QuerySecurity, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.security_information, original.security_information);
}

#[test]
fn server_drive_set_security_request_round_trips() {
    let original = ServerDriveSetSecurityRequest {
        device_io_request: some_device_io_request(MajorFunction::SetSecurity, MinorFunction::from(0)),
        security_information: SecurityInformation::DACL,
        security_descriptor: vec![1, 2, 3, 4, 5],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveSetSecurityRequest::decode(
        some_device_io_request(MajorFunction::SetSecurity, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.security_descriptor, original.security_descriptor);
}

#[test]
fn server_drive_lock_control_request_round_trips() {
    let original = ServerDriveLockControlRequest {
        device_io_request: some_device_io_request(MajorFunction::LockControl, MinorFunction::from(0)),
        operation: LockOperation::Exclusive,
        wait: true,
        locks: vec![RdpLockInfo { length: 100, offset: 0 }],
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = ServerDriveLockControlRequest::decode(
        some_device_io_request(MajorFunction::LockControl, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.locks, original.locks);
    assert_eq!(decoded.wait, original.wait);
}

#[test]
fn device_read_request_round_trips() {
    let original = DeviceReadRequest {
        device_io_request: some_device_io_request(MajorFunction::Read, MinorFunction::from(0)),
        length: 4096,
        offset: 1024,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = DeviceReadRequest::decode(
        some_device_io_request(MajorFunction::Read, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.length, original.length);
    assert_eq!(decoded.offset, original.offset);
}

#[test]
fn device_write_request_round_trips() {
    let original = DeviceWriteRequest {
        device_io_request: some_device_io_request(MajorFunction::Write, MinorFunction::from(0)),
        offset: 2048,
        write_data: b"payload".to_vec(),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = DeviceWriteRequest::decode(
        some_device_io_request(MajorFunction::Write, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.write_data, original.write_data);
    assert_eq!(decoded.offset, original.offset);
}

#[test]
fn device_control_request_round_trips_any_io_ctl_code() {
    let original = DeviceControlRequest {
        header: some_device_io_request(MajorFunction::DeviceControl, MinorFunction::from(0)),
        output_buffer_length: 1024,
        input_buffer_length: 4,
        io_control_code: AnyIoCtlCode(0x0009_0014),
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = DeviceControlRequest::<AnyIoCtlCode>::decode(
        some_device_io_request(MajorFunction::DeviceControl, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.output_buffer_length, original.output_buffer_length);
    assert_eq!(decoded.input_buffer_length, original.input_buffer_length);
    assert_eq!(decoded.io_control_code, original.io_control_code);
}

#[test]
fn device_control_request_round_trips_scard_io_ctl_code() {
    let original = DeviceControlRequest {
        header: some_device_io_request(MajorFunction::DeviceControl, MinorFunction::from(0)),
        output_buffer_length: 256,
        input_buffer_length: 0,
        io_control_code: ScardIoCtlCode::EstablishContext,
    };
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    let decoded = DeviceControlRequest::<ScardIoCtlCode>::decode(
        some_device_io_request(MajorFunction::DeviceControl, MinorFunction::from(0)),
        &mut ReadCursor::new(&encoded[20..]),
    )
    .unwrap();
    assert_eq!(decoded.output_buffer_length, original.output_buffer_length);
    assert_eq!(decoded.io_control_code, original.io_control_code);
}

#[test]
fn device_close_request_encodes_full_fixed_size() {
    let original = DeviceCloseRequest::decode(some_device_io_request(MajorFunction::Close, MinorFunction::from(0)));
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    assert_eq!(encoded.len(), original.size());
}

#[test]
fn device_flush_buffers_request_encodes() {
    let original = DeviceFlushBuffersRequest::decode(some_device_io_request(
        MajorFunction::FlushBuffers,
        MinorFunction::from(0),
    ));
    let encoded = encode_to_vec(original.size(), |dst| original.encode(dst));
    assert_eq!(encoded.len(), original.size());
}

#[test]
fn decode_io_completion_dispatches_create() {
    let decoded = RdpdrPdu::decode_io_completion(
        MajorFunction::Create,
        MinorFunction::from(0),
        None,
        None,
        some_device_io_response(),
        &mut ReadCursor::new(&[5, 0, 0, 0, 1]), // file_id=5, information=FILE_OPENED
    )
    .unwrap();
    assert!(matches!(decoded, RdpdrPdu::DeviceCreateResponse(_)));
}

#[test]
fn decode_io_completion_dispatches_directory_control_by_minor_function() {
    let query_dir = RdpdrPdu::decode_io_completion(
        MajorFunction::DirectoryControl,
        MinorFunction::IRP_MN_QUERY_DIRECTORY,
        Some(FileInformationClassLevel::FILE_BASIC_INFORMATION),
        None,
        some_device_io_response(),
        &mut ReadCursor::new(&0u32.to_le_bytes()),
    )
    .unwrap();
    assert!(matches!(query_dir, RdpdrPdu::ClientDriveQueryDirectoryResponse(_)));

    let notify_change = RdpdrPdu::decode_io_completion(
        MajorFunction::DirectoryControl,
        MinorFunction::IRP_MN_NOTIFY_CHANGE_DIRECTORY,
        None,
        None,
        some_device_io_response(),
        &mut ReadCursor::new(&0u32.to_le_bytes()),
    )
    .unwrap();
    assert!(matches!(
        notify_change,
        RdpdrPdu::ClientDriveNotifyChangeDirectoryResponse(_)
    ));
}

#[test]
fn empty_query_directory_response_padding_is_optional() {
    // MS-RDPEFS 2.2.3.4.10: the trailing Padding byte is optional, so it is consumed when present
    // and a response that ends right after Length is accepted.
    for wire in [&[0u8, 0, 0, 0][..], &[0, 0, 0, 0, 0][..]] {
        let mut src = ReadCursor::new(wire);
        let decoded = RdpdrPdu::decode_io_completion(
            MajorFunction::DirectoryControl,
            MinorFunction::IRP_MN_QUERY_DIRECTORY,
            Some(FileInformationClassLevel::FILE_BASIC_INFORMATION),
            None,
            some_device_io_response(),
            &mut src,
        )
        .unwrap();
        assert!(matches!(decoded, RdpdrPdu::ClientDriveQueryDirectoryResponse(_)));
        assert!(src.is_empty());
    }
}

#[test]
fn decode_io_completion_requires_info_class_for_query_information() {
    let err = RdpdrPdu::decode_io_completion(
        MajorFunction::QueryInformation,
        MinorFunction::from(0),
        None,
        None,
        some_device_io_response(),
        &mut ReadCursor::new(&0u32.to_le_bytes()),
    )
    .unwrap_err();
    assert!(err.to_string().contains("info_class"));
}

#[test]
fn decode_io_completion_rejects_set_volume_information() {
    let err = RdpdrPdu::decode_io_completion(
        MajorFunction::SetVolumeInformation,
        MinorFunction::from(0),
        None,
        None,
        some_device_io_response(),
        &mut ReadCursor::new(&[]),
    )
    .unwrap_err();
    assert!(err.to_string().to_lowercase().contains("majorfunction"));
}

#[derive(Debug, Default)]
struct TrackingServerBackend {
    max_message_size: Option<usize>,
    accepted: Vec<u32>,
    accepted_types: Vec<DeviceType>,
    rejected_device_ids: Vec<u32>,
    reject_removal: bool,
    removed: Vec<u32>,
    reinitialized: Vec<u32>,
    client_name: Option<String>,
    client_version: Option<(u16, u16)>,
    client_versions: Vec<(u16, u16)>,
    device_announce_versions: Vec<Option<(u16, u16)>>,
    set_information: Vec<(DeviceIoResponse, u32)>,
    reads: Vec<(u32, Vec<u8>)>,
    completions: Vec<&'static str>,
    /// Shared, so the calls a server makes while it is dropped can still be read.
    channel_events: Arc<Mutex<Vec<ChannelEvent>>>,
}

/// A device or channel lifecycle call [`TrackingServerBackend`] received, in the order received.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChannelEvent {
    Removed(Vec<u32>),
    Reinitialized(Vec<u32>),
    Abandoned(Vec<u32>),
    Closed,
}

impl TrackingServerBackend {
    fn record(&self, event: ChannelEvent) {
        self.channel_events.lock().unwrap().push(event);
    }
}

impl_as_any!(TrackingServerBackend);

impl RdpdrServerBackend for TrackingServerBackend {
    fn max_message_size(&self) -> Option<usize> {
        self.max_message_size
    }

    fn on_client_announce(&mut self, version_major: u16, version_minor: u16) {
        self.client_version = Some((version_major, version_minor));
        self.client_versions.push((version_major, version_minor));
    }

    fn on_device_announce(&mut self, devices: &[DeviceAnnounceHeader]) -> Vec<(u32, bool)> {
        self.device_announce_versions.push(self.client_version);
        devices
            .iter()
            .map(|device| {
                let device_id = device.device_id();
                let accepted = !self.rejected_device_ids.contains(&device_id);
                if accepted {
                    self.accepted.push(device_id);
                    self.accepted_types.push(device.device_type());
                }
                (device_id, accepted)
            })
            .collect()
    }

    fn on_device_remove(&mut self, device_ids: &[u32]) {
        self.removed.extend_from_slice(device_ids);
        self.record(ChannelEvent::Removed(device_ids.to_vec()));
    }

    fn try_on_device_remove(&mut self, device_ids: &[u32]) -> PduResult<()> {
        if self.reject_removal {
            return Err(ironrdp_pdu::pdu_other_err!("device state cannot be safely removed"));
        }
        self.on_device_remove(device_ids);
        Ok(())
    }

    fn on_reinitialize(&mut self, device_ids: &[u32]) -> PduResult<()> {
        self.try_on_device_remove(device_ids)?;
        self.client_version = None;
        self.reinitialized.extend_from_slice(device_ids);
        self.record(ChannelEvent::Reinitialized(device_ids.to_vec()));
        Ok(())
    }

    fn on_requests_abandoned(&mut self, completion_ids: &[u32]) {
        self.record(ChannelEvent::Abandoned(completion_ids.to_vec()));
    }

    fn close(&mut self) {
        self.record(ChannelEvent::Closed);
    }

    fn on_client_name(&mut self, computer_name: &str) {
        self.client_name = Some(computer_name.to_owned());
    }

    fn on_create_complete(&mut self, _response: &DeviceCreateResponse) -> PduResult<()> {
        self.completions.push("create");
        Ok(())
    }
    fn on_close_complete(&mut self, _response: &DeviceCloseResponse) -> PduResult<()> {
        self.completions.push("close");
        Ok(())
    }
    fn on_read_complete(&mut self, response: &DeviceReadResponse) -> PduResult<()> {
        self.reads
            .push((response.device_io_reply.completion_id, response.read_data.clone()));
        self.completions.push("read");
        Ok(())
    }
    fn on_write_complete(&mut self, _response: &DeviceWriteResponse) -> PduResult<()> {
        self.completions.push("write");
        Ok(())
    }
    fn on_flush_buffers_complete(&mut self, _response: &DeviceFlushBuffersResponse) -> PduResult<()> {
        self.completions.push("flush_buffers");
        Ok(())
    }
    fn on_device_control_complete(&mut self, _response: &DeviceControlResponse) -> PduResult<()> {
        self.completions.push("device_control");
        Ok(())
    }
    fn on_query_information_complete(&mut self, _response: &ClientDriveQueryInformationResponse) -> PduResult<()> {
        self.completions.push("query_information");
        Ok(())
    }
    fn on_set_information_complete(&mut self, response: &ClientDriveSetInformationResponse) -> PduResult<()> {
        self.set_information
            .push((response.device_io_reply().clone(), response.length()));
        self.completions.push("set_information");
        Ok(())
    }
    fn on_query_directory_complete(&mut self, _response: &ClientDriveQueryDirectoryResponse) -> PduResult<()> {
        self.completions.push("query_directory");
        Ok(())
    }
    fn on_notify_change_directory_complete(
        &mut self,
        _response: &ClientDriveNotifyChangeDirectoryResponse,
    ) -> PduResult<()> {
        self.completions.push("notify_change_directory");
        Ok(())
    }
    fn on_query_volume_information_complete(
        &mut self,
        _response: &ClientDriveQueryVolumeInformationResponse,
    ) -> PduResult<()> {
        self.completions.push("query_volume_information");
        Ok(())
    }
    fn on_lock_control_complete(&mut self, _response: &ClientDriveLockControlResponse) -> PduResult<()> {
        self.completions.push("lock_control");
        Ok(())
    }
    fn on_query_security_complete(&mut self, _response: &ClientDriveQuerySecurityResponse) -> PduResult<()> {
        self.completions.push("query_security");
        Ok(())
    }
    fn on_set_security_complete(&mut self, _response: &ClientDriveSetSecurityResponse) -> PduResult<()> {
        self.completions.push("set_security");
        Ok(())
    }
}

/// Drives a fresh [`RdpdrServer`] through the MS-RDPEFS handshake up to the client capabilities.
/// Returns the `client_id` the server generated so callers can build further
/// server-perspective client replies if needed.
fn handshake_to_capability_exchange(server: &mut RdpdrServer) -> u32 {
    handshake_to_capability_exchange_with_version(server, 1, VERSION_MINOR_RDP51)
}

fn handshake_to_capability_exchange_with_version(
    server: &mut RdpdrServer,
    version_major: u16,
    version_minor: u16,
) -> u32 {
    let started = server.start().unwrap();
    assert_eq!(started.len(), 1);
    let client_id = read_u32(&started[0].encode_unframed_pdu().unwrap()[4..]);

    let announce_reply = encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
        version_major,
        version_minor,
        client_id,
        kind: VersionAndIdPduKind::ClientAnnounceReply,
    }))
    .unwrap();
    assert!(server.process(&announce_reply).unwrap().is_empty());

    let name_request = encode_vec(&RdpdrPdu::ClientNameRequest(ClientNameRequest::new(
        "test-client".to_owned(),
        ClientNameRequestUnicodeFlag::Unicode,
    )))
    .unwrap();
    let capability_and_confirm = server.process(&name_request).unwrap();
    assert_eq!(capability_and_confirm.len(), 2);
    client_id
}

fn handshake_to_active(server: &mut RdpdrServer) -> u32 {
    handshake_to_active_with_version(server, 1, VERSION_MINOR_RDP51)
}

fn handshake_to_active_with_version(server: &mut RdpdrServer, version_major: u16, version_minor: u16) -> u32 {
    let client_id = handshake_to_capability_exchange_with_version(server, version_major, version_minor);
    let capability_response = encode_vec(&RdpdrPdu::CoreCapability(CoreCapability {
        capabilities: vec![CapabilityMessage::new_general(0), CapabilityMessage::new_drive()],
        kind: CoreCapabilityKind::ClientCoreCapabilityResponse,
    }))
    .unwrap();
    assert_eq!(server.process(&capability_response).unwrap().len(), 1);

    client_id
}

// oracle: spec MS-RDPEFS §3.3.5.1.5 requires User Logged On immediately after supported client capabilities.
// https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/2ecd5c18-8c8c-4f5d-97ef-794ce19e91ba
#[test]
fn server_sends_user_logged_on_after_supported_client_capabilities() {
    let mut server = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
    handshake_to_capability_exchange(&mut server);
    let response = encode_vec(&RdpdrPdu::CoreCapability(CoreCapability::new_response(vec![
        CapabilityMessage::new_general(0),
        CapabilityMessage::new_drive(),
    ])))
    .unwrap();
    let messages = server.process(&response).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].encode_unframed_pdu().unwrap(),
        [0x72, 0x44, 0x4c, 0x55] // Component = RDPDR_CTYP_CORE; PacketId = PAKID_CORE_USER_LOGGEDON.
    );
}

// oracle: spec MS-RDPEFS §3.3.5.1.5 permits User Logged On only when extendedPDU includes 0x00000004.
// The field layout is MS-RDPEFS 2.2.2.7.1, General Capability Set.
// https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/06c7cb30-303d-4fa2-b396-806df8ac1501
#[test]
fn server_omits_user_logged_on_when_client_does_not_support_it() {
    let mut server = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
    handshake_to_capability_exchange(&mut server);
    let mut response = encode_vec(&RdpdrPdu::CoreCapability(CoreCapability::new_response(vec![
        CapabilityMessage::new_general(0),
    ])))
    .unwrap();
    let extended_pdu = 4 /* SharedHeader */
        + 4 /* NumCapabilities and padding */
        + 8 /* Header */
        + 4 /* osType */
        + 4 /* osVersion */
        + 2 /* protocolMajorVersion */
        + 2 /* protocolMinorVersion */
        + 4 /* ioCode1 */
        + 4 /* ioCode2 */;
    response[extended_pdu..extended_pdu + 4 /* extendedPDU */].copy_from_slice(&3u32.to_le_bytes());
    assert!(server.process(&response).unwrap().is_empty());
}

/// Extracts the `CompletionId` a `drive_*` method embedded in a sent
/// `PAKID_CORE_DEVICE_IOREQUEST` (`SharedHeader` at bytes 0..4, then `DeviceIoRequest`'s
/// `DeviceId`/`FileId`/`CompletionId` at 4..8/8..12/12..16).
fn completion_id_of(message: &SvcMessage) -> u32 {
    read_u32(&message.encode_unframed_pdu().unwrap()[12..])
}

fn some_completion(device_id: u32, completion_id: u32) -> DeviceIoResponse {
    DeviceIoResponse {
        device_id,
        completion_id,
        io_status: NtStatus::SUCCESS,
    }
}

fn announce_drive(server: &mut RdpdrServer, device_id: u32) -> Vec<SvcMessage> {
    let mut devices = Devices::new();
    devices.add_drive(device_id, "DL".to_owned());
    let announce = encode_vec(&RdpdrPdu::ClientDeviceListAnnounce(ClientDeviceListAnnounce {
        device_list: devices.clone_inner(),
    }))
    .unwrap();
    server.process(&announce).unwrap()
}

fn duplicate_announce_reply() -> Vec<u8> {
    encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
        version_major: 1,
        version_minor: VERSION_MINOR_RDP51,
        client_id: 0,
        kind: VersionAndIdPduKind::ClientAnnounceReply,
    }))
    .unwrap()
}

#[test]
fn server_start_sends_server_announce_request() {
    let mut server = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
    let started = server.start().unwrap();
    assert_eq!(started.len(), 1);
    let encoded = started[0].encode_unframed_pdu().unwrap();
    // Component::RdpdrCtypCore (0x4472) + PacketId::CoreServerAnnounce (0x496E), both LE u16.
    assert_eq!(&encoded[..4], &[0x72, 0x44, 0x6E, 0x49]);
}

#[test]
fn full_handshake_reaches_active_state() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    // Only reachable once the handshake landed the server in `Active`: earlier states
    // reject drive I/O outright (see `drive_io_before_active_is_rejected` below).
    assert!(server.drive_close(1, 1).is_ok());
    assert_eq!(
        server
            .downcast_backend::<TrackingServerBackend>()
            .unwrap()
            .client_name
            .as_deref(),
        Some("test-client")
    );
}

#[test]
fn server_client_announce_notifies_actual_version_before_devices() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    server.start().unwrap();
    let reply = encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
        version_major: 2,
        version_minor: 13,
        client_id: 17,
        kind: VersionAndIdPduKind::ClientAnnounceReply,
    }))
    .unwrap();

    // Both version fields are present, but the incomplete ClientId makes the announcement invalid.
    assert!(server.process(&reply[..8]).is_err());
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(backend.client_version, None);
    assert!(backend.client_versions.is_empty());

    assert!(server.process(&reply).unwrap().is_empty());
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(backend.client_version, Some((2, 13)));
    assert_eq!(backend.client_versions, [(2, 13)]);

    let name_request = encode_vec(&RdpdrPdu::ClientNameRequest(ClientNameRequest::new(
        "test-client".to_owned(),
        ClientNameRequestUnicodeFlag::Unicode,
    )))
    .unwrap();
    server.process(&name_request).unwrap();
    announce_drive(&mut server, 42);
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(backend.device_announce_versions, [Some((2, 13))]);
}

#[test]
fn server_reinitialization_replaces_client_version_after_reset() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active_with_version(&mut server, 1, 13);
    announce_drive(&mut server, 42);
    let lower_version = duplicate_announce_reply();

    assert!(server.process(&lower_version[..8]).is_err());
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(backend.client_version, Some((1, 13)));
    assert_eq!(backend.client_versions, [(1, 13)]);
    assert!(backend.reinitialized.is_empty());

    assert!(server.process(&lower_version).unwrap().is_empty());
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    // on_reinitialize clears the version; notifying before that reset would leave None here.
    assert_eq!(backend.client_version, Some((1, VERSION_MINOR_RDP51)));
    assert_eq!(backend.client_versions, [(1, 13), (1, VERSION_MINOR_RDP51)]);
    assert_eq!(backend.reinitialized, [42]);

    let name_request = encode_vec(&RdpdrPdu::ClientNameRequest(ClientNameRequest::new(
        "test-client".to_owned(),
        ClientNameRequestUnicodeFlag::Unicode,
    )))
    .unwrap();
    server.process(&name_request).unwrap();
    announce_drive(&mut server, 43);
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(
        backend.device_announce_versions,
        [Some((1, 13)), Some((1, VERSION_MINOR_RDP51))]
    );
}

#[test]
fn drive_io_before_active_is_rejected() {
    let mut server = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
    let err = server.drive_close(1, 1).unwrap_err();
    assert!(err.to_string().to_lowercase().contains("active"));
}

#[test]
fn duplicate_client_announce_reply_while_active_reinitializes() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    // A stale in-flight IRP from before the re-init must not reach the backend once
    // its (now-cleared) CompletionId shows up in a completion.
    let stale = server.drive_close(1, 1).unwrap();
    let stale_completion_id = completion_id_of(&stale[0]);

    let duplicate_announce = duplicate_announce_reply();
    assert!(server.process(&duplicate_announce).unwrap().is_empty());

    // Back in AwaitingAnnounce: drive I/O is rejected again until the handshake redoes.
    assert!(server.drive_close(1, 1).is_err());

    // Re-run the handshake from ClientNameRequest onward (the ClientAnnounceReply above
    // already landed) and confirm the session is usable again.
    let name_request = encode_vec(&RdpdrPdu::ClientNameRequest(ClientNameRequest::new(
        "test-client".to_owned(),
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
    assert!(server.drive_close(1, 1).is_ok());

    // The stale completion is now orphaned: ignored, not routed to the backend.
    let stale_completion = encode_vec(&RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
        device_io_response: some_completion(1, stale_completion_id),
    }))
    .unwrap();
    assert!(server.process(&stale_completion).unwrap().is_empty());
    assert!(
        !server
            .downcast_backend::<TrackingServerBackend>()
            .unwrap()
            .completions
            .contains(&"close")
    );
}

// oracle: mutant keeping the CompletionId of a request whose PDU could not be encoded registered, so that a completion
// carrying it reaches the backend as if the request had been sent.
#[test]
fn a_drive_request_that_cannot_be_encoded_is_not_left_outstanding() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    // The id the failed request took is derived below from sequential allocation, so two requests that succeed pin
    // that the server allocates consecutive CompletionIds.
    let first = completion_id_of(&server.drive_close(1, 7).unwrap()[0]);
    let second = completion_id_of(&server.drive_close(1, 7).unwrap()[0]);
    assert_eq!(second, first.wrapping_add(1));

    // A Set Information request encodes only five classes, and the Standard class isn't one of them.
    let unencodable = FileInformationClass::Standard(FileStandardInformation {
        allocation_size: 0,
        end_of_file: 0,
        number_of_links: 1,
        delete_pending: Boolean::False,
        directory: Boolean::False,
    });
    server.drive_set_information(1, 7, unencodable).unwrap_err();
    // The failed request took the id after the second, and the next request takes the one after that.
    let failed_completion_id = second.wrapping_add(1);
    let next = completion_id_of(&server.drive_close(1, 7).unwrap()[0]);
    assert_eq!(next, failed_completion_id.wrapping_add(1));

    let encodable = FileInformationClass::EndOfFile(FileEndOfFileInformation { end_of_file: 0 });
    let request = ServerDriveSetInformationRequest {
        device_io_request: DeviceIoRequest {
            device_id: 1,
            file_id: 7,
            completion_id: failed_completion_id,
            major_function: MajorFunction::SetInformation,
            minor_function: MinorFunction::from(0),
        },
        set_buffer: encodable,
    };
    let completion = encode_vec(&RdpdrPdu::ClientDriveSetInformationResponse(
        ClientDriveSetInformationResponse::new(&request, NtStatus::SUCCESS).unwrap(),
    ))
    .unwrap();
    assert!(server.process(&completion).unwrap().is_empty());
    assert!(
        server
            .downcast_backend::<TrackingServerBackend>()
            .unwrap()
            .completions
            .is_empty()
    );
}

// oracle: mutant ignoring the backend's inbound message size limit on the static channel processor.
#[test]
fn server_forwards_backend_max_message_size() {
    let default_server = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
    assert_eq!(default_server.max_message_size(), None);

    let bounded_server = RdpdrServer::new(Box::new(TrackingServerBackend {
        max_message_size: Some(32),
        ..Default::default()
    }));
    assert_eq!(bounded_server.max_message_size(), Some(32));

    let mut channel = StaticVirtualChannel::new(bounded_server);
    assert_eq!(channel.start().unwrap().len(), 1);

    let within_limit = StaticVirtualChannel::chunkify(vec![SvcMessage::from(duplicate_announce_reply())]).unwrap();
    assert!(channel.process(within_limit[0].filled()).unwrap().is_empty());

    let over_limit = StaticVirtualChannel::chunkify(vec![SvcMessage::from(RdpdrPdu::ClientNameRequest(
        ClientNameRequest::new(
            "client-name-exceeding-32-bytes".to_owned(),
            ClientNameRequestUnicodeFlag::Unicode,
        ),
    ))])
    .unwrap();
    assert!(channel.process(over_limit[0].filled()).is_err());
}

// oracle: mutant retaining backend devices after the protocol forgets them, or resetting state before decoding the reply.
#[test]
fn server_reinitialization_notifies_backend_of_forgotten_devices() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);
    let accepted = announce_drive(&mut server, 42);
    assert_eq!(
        ntstatus_at(&accepted[0].encode_unframed_pdu().unwrap(), 8),
        NtStatus::SUCCESS
    );

    let duplicate = duplicate_announce_reply();
    assert!(server.process(&duplicate[..4 /* SharedHeader */]).is_err());
    assert!(
        server
            .downcast_backend::<TrackingServerBackend>()
            .unwrap()
            .removed
            .is_empty()
    );
    assert!(server.drive_close(42, 1).is_ok());

    server.process(&duplicate).unwrap();
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(backend.accepted_types, [DeviceType::Filesystem]);
    assert_eq!(backend.removed, [42]);
    assert_eq!(backend.reinitialized, [42]);
}

// oracle: mutant accepting a new initialization after the backend rejects device cleanup.
#[test]
fn server_reinitialization_propagates_backend_failure() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend {
        reject_removal: true,
        ..Default::default()
    }));
    handshake_to_active(&mut server);
    announce_drive(&mut server, 42);
    let duplicate = duplicate_announce_reply();
    assert!(server.process(&duplicate).is_err());
    assert!(server.drive_close(42, 1).is_ok());
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(backend.client_version, Some((1, VERSION_MINOR_RDP51)));
    assert_eq!(backend.client_versions, [(1, VERSION_MINOR_RDP51)]);

    server
        .downcast_backend_mut::<TrackingServerBackend>()
        .unwrap()
        .reject_removal = false;
    server.process(&duplicate).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().removed,
        [42]
    );
}

#[test]
fn device_announce_accepts_and_rejects_per_backend_decision() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend {
        rejected_device_ids: vec![2],
        ..Default::default()
    }));
    handshake_to_active(&mut server);

    let announce = encode_vec(&RdpdrPdu::ClientDeviceListAnnounce(ClientDeviceListAnnounce {
        device_list: vec![
            DeviceAnnounceHeader::new_smartcard(1),
            DeviceAnnounceHeader::new_smartcard(2),
        ],
    }))
    .unwrap();
    let responses = server.process(&announce).unwrap();
    assert_eq!(responses.len(), 2);

    for response in &responses {
        let encoded = response.encode_unframed_pdu().unwrap();
        let device_id = read_u32(&encoded[4..]);
        let result_code = ntstatus_at(&encoded, 8);
        if device_id == 1 {
            assert_eq!(result_code, NtStatus::SUCCESS);
        } else {
            assert_eq!(device_id, 2);
            assert_eq!(result_code, NtStatus::ACCESS_DENIED);
        }
    }

    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(backend.accepted, vec![1]);
    assert_eq!(backend.accepted_types, vec![DeviceType::Smartcard]);
}

#[test]
fn device_list_remove_notifies_backend() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let announce = encode_vec(&RdpdrPdu::ClientDeviceListAnnounce(ClientDeviceListAnnounce {
        device_list: vec![DeviceAnnounceHeader::new_smartcard(1)],
    }))
    .unwrap();
    server.process(&announce).unwrap();

    let remove = encode_vec(&RdpdrPdu::ClientDeviceListRemove(ClientDeviceListRemove {
        device_list: vec![1],
    }))
    .unwrap();
    assert!(server.process(&remove).unwrap().is_empty());
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().removed,
        vec![1]
    );
}

// oracle: mutant ignoring a backend failure while removing a device.
#[test]
fn device_remove_propagates_backend_failure() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend {
        reject_removal: true,
        ..Default::default()
    }));
    handshake_to_active(&mut server);
    announce_drive(&mut server, 42);
    let remove = encode_vec(&RdpdrPdu::ClientDeviceListRemove(ClientDeviceListRemove {
        device_list: vec![42],
    }))
    .unwrap();
    assert!(server.process(&remove).is_err());

    server
        .downcast_backend_mut::<TrackingServerBackend>()
        .unwrap()
        .reject_removal = false;
    let duplicate = duplicate_announce_reply();
    server.process(&duplicate).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().removed,
        [42]
    );
}

#[test]
fn orphaned_completion_id_is_ignored() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let orphan = encode_vec(&RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
        device_io_response: some_completion(1, 0xDEAD_BEEF),
    }))
    .unwrap();
    assert!(server.process(&orphan).unwrap().is_empty());
    assert!(
        server
            .downcast_backend::<TrackingServerBackend>()
            .unwrap()
            .completions
            .is_empty()
    );
}

#[test]
fn drive_create_completion_round_trips_response_data() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server
        .drive_create(
            1,
            "\\subdir\\file.txt",
            DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    assert_eq!(sent.len(), 1);
    let completion_id = completion_id_of(&sent[0]);

    let completion = encode_vec(&RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
        device_io_reply: some_completion(1, completion_id),
        file_id: 7,
        information: Information::FILE_OPENED,
    }))
    .unwrap();
    assert!(server.process(&completion).unwrap().is_empty());
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["create"]
    );
}

// oracle: spec MS-SMB2 §2.2.13 - ShareAccess defines only FILE_SHARE_READ, FILE_SHARE_WRITE and FILE_SHARE_DELETE
// (0x1, 0x2 and 0x4).
// oracle: spec MS-FSA §2.1.5.1 - an open whose ShareAccess is not a valid value MUST fail with
// STATUS_INVALID_PARAMETER, which a Windows client returned for every open while every bit was sent; so no bit
// outside 0x7 is set.
// oracle: spec MS-RDPEFS §2.2.1.1, §2.2.1.4 and §2.2.1.4.1 - SharedAccess follows the 4-byte RDPDR_HEADER (§2.2.1.1),
// the 20-byte DR_DEVICE_IOREQUEST (§2.2.1.4), then DesiredAccess, AllocationSize and FileAttributes (§2.2.1.4.1).
// oracle: mutant one of the three sharing modes left out; enabling all three is a server choice no outside source
// states.
#[test]
fn drive_create_sends_only_the_defined_share_access_bits() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server
        .drive_create(
            1,
            "\\file.txt",
            DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
            CreateDisposition::FILE_OPEN,
            CreateOptions::empty(),
        )
        .unwrap();
    let bytes = sent[0].encode_unframed_pdu().unwrap();
    const SHARED_ACCESS: usize = 4 /* RDPDR_HEADER */
        + 20 /* DR_DEVICE_IOREQUEST */
        + 4 /* DesiredAccess */
        + 8 /* AllocationSize */
        + 4 /* FileAttributes */;
    let shared_access = read_u32(&bytes[SHARED_ACCESS..]);
    assert_eq!(
        shared_access & !0x7,
        0,
        "undefined ShareAccess bits: {shared_access:#x}"
    );
    assert_eq!(shared_access, 0x7);
}

#[test]
fn drive_close_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server.drive_close(1, 7).unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
        device_io_response: some_completion(1, completion_id),
    }))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["close"]
    );
}

#[test]
fn drive_read_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server.drive_read(1, 7, 4096, 0).unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
        device_io_reply: some_completion(1, completion_id),
        read_data: vec![1, 2, 3],
    }))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["read"]
    );
}

#[test]
fn drive_write_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server.drive_write(1, 7, vec![1, 2, 3], 0).unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
        device_io_reply: some_completion(1, completion_id),
        length: 3,
    }))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["write"]
    );
}

#[test]
fn drive_flush_buffers_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server.drive_flush_buffers(1, 7).unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::DeviceFlushBuffersResponse(DeviceFlushBuffersResponse {
        device_io_response: some_completion(1, completion_id),
    }))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["flush_buffers"]
    );
}

#[test]
fn drive_device_control_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server.drive_device_control(1, 7, 0x1234, vec![1, 2, 3], 0).unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::DeviceControlResponse(DeviceControlResponse {
        device_io_reply: some_completion(1, completion_id),
        output_buffer: None,
    }))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["device_control"]
    );
}

#[test]
fn drive_query_information_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server
        .drive_query_information(1, 7, FileInformationClassLevel::FILE_BASIC_INFORMATION)
        .unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::ClientDriveQueryInformationResponse(
        ClientDriveQueryInformationResponse {
            device_io_response: some_completion(1, completion_id),
            buffer: None,
        },
    ))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["query_information"]
    );
}

#[test]
fn drive_set_information_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server
        .drive_set_information(
            1,
            7,
            FileInformationClass::EndOfFile(FileEndOfFileInformation { end_of_file: 0 }),
        )
        .unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let request = ServerDriveSetInformationRequest {
        device_io_request: DeviceIoRequest {
            device_id: 1,
            file_id: 7,
            completion_id,
            major_function: MajorFunction::SetInformation,
            minor_function: MinorFunction::from(0),
        },
        set_buffer: FileInformationClass::EndOfFile(FileEndOfFileInformation { end_of_file: 0 }),
    };
    let response = ClientDriveSetInformationResponse::new(&request, NtStatus::SUCCESS).unwrap();
    let completion = encode_vec(&RdpdrPdu::ClientDriveSetInformationResponse(response)).unwrap();
    server.process(&completion).unwrap();
    let backend = server.downcast_backend::<TrackingServerBackend>().unwrap();
    assert_eq!(backend.completions, vec!["set_information"]);
    assert_eq!(backend.set_information, vec![(some_completion(1, completion_id), 8)]);
}

#[test]
fn drive_query_directory_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server
        .drive_query_directory(
            1,
            7,
            FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
            "*",
            true,
        )
        .unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::ClientDriveQueryDirectoryResponse(
        ClientDriveQueryDirectoryResponse {
            device_io_reply: some_completion(1, completion_id),
            entries: Vec::new(),
        },
    ))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["query_directory"]
    );
}

#[test]
fn drive_notify_change_directory_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server.drive_notify_change_directory(1, 7, true, 0x1).unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::ClientDriveNotifyChangeDirectoryResponse(
        ClientDriveNotifyChangeDirectoryResponse {
            device_io_reply: some_completion(1, completion_id),
            buffer: Vec::new(),
        },
    ))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["notify_change_directory"]
    );
}

#[test]
fn drive_query_volume_information_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server
        .drive_query_volume_information(1, 7, FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION)
        .unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
        ClientDriveQueryVolumeInformationResponse {
            device_io_reply: some_completion(1, completion_id),
            buffer: None,
        },
    ))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["query_volume_information"]
    );
}

#[test]
fn drive_lock_control_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server
        .drive_lock_control(
            1,
            7,
            LockOperation::Exclusive,
            true,
            vec![RdpLockInfo { length: 10, offset: 0 }],
        )
        .unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::ClientDriveLockControlResponse(
        ClientDriveLockControlResponse {
            device_io_reply: some_completion(1, completion_id),
        },
    ))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["lock_control"]
    );
}

#[test]
fn drive_query_security_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server.drive_query_security(1, 7, SecurityInformation::OWNER).unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::ClientDriveQuerySecurityResponse(
        ClientDriveQuerySecurityResponse {
            device_io_response: some_completion(1, completion_id),
            security_descriptor: None,
        },
    ))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["query_security"]
    );
}

#[test]
fn drive_set_security_completion_round_trips() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let sent = server
        .drive_set_security(1, 7, SecurityInformation::DACL, vec![0x01, 0x02])
        .unwrap();
    let completion_id = completion_id_of(&sent[0]);
    let completion = encode_vec(&RdpdrPdu::ClientDriveSetSecurityResponse(
        ClientDriveSetSecurityResponse {
            device_io_response: some_completion(1, completion_id),
            length: 0,
        },
    ))
    .unwrap();
    server.process(&completion).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().completions,
        vec!["set_security"]
    );
}

#[rstest]
#[case::create(
    RdpdrServerMessage::Create {
        device_id: 1,
        path: "\\subdir\\file.txt".to_owned(),
        desired_access: DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
        create_disposition: CreateDisposition::FILE_OPEN,
        create_options: CreateOptions::empty(),
    },
    |server: &mut RdpdrServer| server.drive_create(
        1,
        "\\subdir\\file.txt",
        DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
        CreateDisposition::FILE_OPEN,
        CreateOptions::empty(),
    ),
)]
#[case::read(
    RdpdrServerMessage::Read { device_id: 2, file_id: 7, length: 4096, offset: 512 },
    |server: &mut RdpdrServer| server.drive_read(2, 7, 4096, 512),
)]
#[case::write(
    RdpdrServerMessage::Write { device_id: 3, file_id: 8, data: vec![1, 2, 3], offset: 64 },
    |server: &mut RdpdrServer| server.drive_write(3, 8, vec![1, 2, 3], 64),
)]
#[case::close(
    RdpdrServerMessage::Close { device_id: 4, file_id: 9 },
    |server: &mut RdpdrServer| server.drive_close(4, 9),
)]
#[case::flush_buffers(
    RdpdrServerMessage::FlushBuffers { device_id: 5, file_id: 10 },
    |server: &mut RdpdrServer| server.drive_flush_buffers(5, 10),
)]
#[case::query_information(
    RdpdrServerMessage::QueryInformation {
        device_id: 6,
        file_id: 11,
        info_class: FileInformationClassLevel::FILE_BASIC_INFORMATION,
    },
    |server: &mut RdpdrServer| server.drive_query_information(6, 11, FileInformationClassLevel::FILE_BASIC_INFORMATION),
)]
#[case::set_information(
    RdpdrServerMessage::SetInformation {
        device_id: 7,
        file_id: 12,
        set_buffer: FileInformationClass::EndOfFile(FileEndOfFileInformation { end_of_file: 99 }),
    },
    |server: &mut RdpdrServer| server.drive_set_information(
        7,
        12,
        FileInformationClass::EndOfFile(FileEndOfFileInformation { end_of_file: 99 }),
    ),
)]
#[case::query_directory(
    RdpdrServerMessage::QueryDirectory {
        device_id: 8,
        file_id: 13,
        info_class: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
        path: "*".to_owned(),
        initial_query: true,
    },
    |server: &mut RdpdrServer| server.drive_query_directory(
        8,
        13,
        FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
        "*",
        true,
    ),
)]
#[case::notify_change_directory(
    RdpdrServerMessage::NotifyChangeDirectory { device_id: 9, file_id: 14, watch_tree: true, completion_filter: 0x1 },
    |server: &mut RdpdrServer| server.drive_notify_change_directory(9, 14, true, 0x1),
)]
#[case::query_volume_information(
    RdpdrServerMessage::QueryVolumeInformation {
        device_id: 10,
        file_id: 15,
        fs_info_class: FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION,
    },
    |server: &mut RdpdrServer| server.drive_query_volume_information(
        10,
        15,
        FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION,
    ),
)]
#[case::lock_control(
    RdpdrServerMessage::LockControl {
        device_id: 11,
        file_id: 16,
        operation: LockOperation::Exclusive,
        wait: true,
        locks: vec![RdpLockInfo { length: 10, offset: 20 }],
    },
    |server: &mut RdpdrServer| server.drive_lock_control(
        11,
        16,
        LockOperation::Exclusive,
        true,
        vec![RdpLockInfo { length: 10, offset: 20 }],
    ),
)]
#[case::query_security(
    RdpdrServerMessage::QuerySecurity { device_id: 12, file_id: 17, security_information: SecurityInformation::OWNER },
    |server: &mut RdpdrServer| server.drive_query_security(12, 17, SecurityInformation::OWNER),
)]
#[case::set_security(
    RdpdrServerMessage::SetSecurity {
        device_id: 13,
        file_id: 18,
        security_information: SecurityInformation::DACL,
        security_descriptor: vec![0x01, 0x02],
    },
    |server: &mut RdpdrServer| server.drive_set_security(13, 18, SecurityInformation::DACL, vec![0x01, 0x02]),
)]
#[case::device_control(
    RdpdrServerMessage::DeviceControl {
        device_id: 14,
        file_id: 19,
        io_control_code: 0x1234,
        input_buffer: vec![4, 5, 6],
        output_buffer_length: 32,
    },
    |server: &mut RdpdrServer| server.drive_device_control(14, 19, 0x1234, vec![4, 5, 6], 32),
)]
fn drive_request_sends_the_named_request_and_reports_its_completion_id(
    #[case] message: RdpdrServerMessage,
    #[case] named_method: fn(&mut RdpdrServer) -> PduResult<Vec<SvcMessage>>,
) {
    let mut by_message = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
    handshake_to_active(&mut by_message);
    let mut by_method = RdpdrServer::new(Box::new(NoopRdpdrServerBackend));
    handshake_to_active(&mut by_method);

    // An earlier request on each server, so that the one under test has a CompletionId to follow.
    let earlier = by_message
        .drive_request(RdpdrServerMessage::Close {
            device_id: 1,
            file_id: 1,
        })
        .unwrap();
    by_method.drive_close(1, 1).unwrap();

    let on_wire = request_on_the_wire(&message, earlier.completion_id.wrapping_add(1));
    let input_buffer = match &message {
        RdpdrServerMessage::DeviceControl { input_buffer, .. } => input_buffer.clone(),
        _ => Vec::new(),
    };
    let request = by_message.drive_request(message).unwrap();
    let expected = named_method(&mut by_method).unwrap();

    // oracle: spec MS-RDPEFS §2.2.1.4 - the request opens with RDPDR_CTYP_CORE and PAKID_CORE_DEVICE_IOREQUEST.
    let bytes = request.messages[0].encode_unframed_pdu().unwrap();
    assert_eq!(bytes[..4], [0x72, 0x44, 0x52, 0x49]);

    // oracle: spec MS-RDPEFS §2.2.1.4 and §2.2.3.3 for the layout, and the drive_* documentation for the values the
    // message doesn't carry.
    let mut src = ReadCursor::new(&bytes[4..]);
    let header = DeviceIoRequest::decode(&mut src).unwrap();
    let decoded = ServerDriveIoRequest::decode(header, &mut src).unwrap();
    assert_eq!(decoded, on_wire);
    // The decoder leaves a device control request's InputBuffer, which ends the request, unread.
    // Every other case gives an empty one.
    assert!(bytes.ends_with(&input_buffer));

    // oracle: mutant a drive_* method registering more than one request, which would skip a CompletionId.
    assert_eq!(request.completion_id, earlier.completion_id.wrapping_add(1));
    assert_eq!(request.messages.len(), 1);

    // oracle: mutant an arm of drive_request calling another drive_* method, or passing its arguments in another order.
    assert_eq!(
        request
            .messages
            .iter()
            .map(|message| message.encode_unframed_pdu().unwrap())
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|message| message.encode_unframed_pdu().unwrap())
            .collect::<Vec<_>>()
    );
    // oracle: spec MS-RDPEFS §2.2.1.4 - CompletionId follows the 4-byte Header, DeviceId and FileId in
    // DR_DEVICE_IOREQUEST.
    assert_eq!(request.completion_id, completion_id_of(&request.messages[0]));
}

/// The request a client should read for `message`, with the values MS-RDPEFS and the `drive_*` documentation fix for
/// the fields the message doesn't carry.
fn request_on_the_wire(message: &RdpdrServerMessage, completion_id: u32) -> ServerDriveIoRequest {
    let header = |device_id, file_id, major_function, minor_function| DeviceIoRequest {
        device_id,
        file_id,
        completion_id,
        major_function,
        minor_function,
    };
    // MinorFunction is meaningful only for IRP_MJ_DIRECTORY_CONTROL.
    let none = MinorFunction::from(0);

    match message {
        RdpdrServerMessage::Create {
            device_id,
            path,
            desired_access,
            create_disposition,
            create_options,
        } => ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
            device_io_request: header(*device_id, 0, MajorFunction::Create, none),
            desired_access: desired_access.clone(),
            allocation_size: 0,
            file_attributes: FileAttributes::empty(),
            // oracle: spec MS-SMB2 §2.2.13 - FILE_SHARE_READ, FILE_SHARE_WRITE and FILE_SHARE_DELETE are 0x1, 0x2
            // and 0x4.
            // Enabling all three is a server choice, which drive_create_sends_only_the_defined_share_access_bits pins.
            shared_access: SharedAccess::from_bits_retain(0x0000_0007),
            create_disposition: *create_disposition,
            create_options: create_options.clone(),
            path: path.clone(),
        }),
        RdpdrServerMessage::Read {
            device_id,
            file_id,
            length,
            offset,
        } => ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: header(*device_id, *file_id, MajorFunction::Read, none),
            length: *length,
            offset: *offset,
        }),
        RdpdrServerMessage::Write {
            device_id,
            file_id,
            data,
            offset,
        } => ServerDriveIoRequest::DeviceWriteRequest(DeviceWriteRequest {
            device_io_request: header(*device_id, *file_id, MajorFunction::Write, none),
            offset: *offset,
            write_data: data.clone(),
        }),
        RdpdrServerMessage::Close { device_id, file_id } => {
            ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest {
                device_io_request: header(*device_id, *file_id, MajorFunction::Close, none),
            })
        }
        RdpdrServerMessage::FlushBuffers { device_id, file_id } => {
            ServerDriveIoRequest::DeviceFlushBuffersRequest(DeviceFlushBuffersRequest {
                device_io_request: header(*device_id, *file_id, MajorFunction::FlushBuffers, none),
            })
        }
        RdpdrServerMessage::QueryInformation {
            device_id,
            file_id,
            info_class,
        } => ServerDriveIoRequest::ServerDriveQueryInformationRequest(ServerDriveQueryInformationRequest {
            device_io_request: header(*device_id, *file_id, MajorFunction::QueryInformation, none),
            file_info_class_lvl: info_class.clone(),
        }),
        RdpdrServerMessage::SetInformation {
            device_id,
            file_id,
            set_buffer,
        } => ServerDriveIoRequest::ServerDriveSetInformationRequest(ServerDriveSetInformationRequest {
            device_io_request: header(*device_id, *file_id, MajorFunction::SetInformation, none),
            set_buffer: set_buffer.clone(),
        }),
        RdpdrServerMessage::QueryDirectory {
            device_id,
            file_id,
            info_class,
            path,
            initial_query,
        } => ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(ServerDriveQueryDirectoryRequest {
            device_io_request: header(
                *device_id,
                *file_id,
                MajorFunction::DirectoryControl,
                MinorFunction::IRP_MN_QUERY_DIRECTORY,
            ),
            file_info_class_lvl: info_class.clone(),
            initial_query: u8::from(*initial_query),
            path: path.clone(),
        }),
        RdpdrServerMessage::NotifyChangeDirectory {
            device_id,
            file_id,
            watch_tree,
            completion_filter,
        } => ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(ServerDriveNotifyChangeDirectoryRequest {
            device_io_request: header(
                *device_id,
                *file_id,
                MajorFunction::DirectoryControl,
                MinorFunction::IRP_MN_NOTIFY_CHANGE_DIRECTORY,
            ),
            watch_tree: u8::from(*watch_tree),
            completion_filter: *completion_filter,
        }),
        RdpdrServerMessage::QueryVolumeInformation {
            device_id,
            file_id,
            fs_info_class,
        } => ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(ServerDriveQueryVolumeInformationRequest {
            device_io_request: header(*device_id, *file_id, MajorFunction::QueryVolumeInformation, none),
            fs_info_class_lvl: fs_info_class.clone(),
        }),
        RdpdrServerMessage::LockControl {
            device_id,
            file_id,
            operation,
            wait,
            locks,
        } => ServerDriveIoRequest::ServerDriveLockControlRequest(ServerDriveLockControlRequest {
            device_io_request: header(*device_id, *file_id, MajorFunction::LockControl, none),
            operation: *operation,
            wait: *wait,
            locks: locks.clone(),
        }),
        RdpdrServerMessage::QuerySecurity {
            device_id,
            file_id,
            security_information,
        } => ServerDriveIoRequest::ServerDriveQuerySecurityRequest(ServerDriveQuerySecurityRequest {
            device_io_request: header(*device_id, *file_id, MajorFunction::QuerySecurity, none),
            security_information: *security_information,
        }),
        RdpdrServerMessage::SetSecurity {
            device_id,
            file_id,
            security_information,
            security_descriptor,
        } => ServerDriveIoRequest::ServerDriveSetSecurityRequest(ServerDriveSetSecurityRequest {
            device_io_request: header(*device_id, *file_id, MajorFunction::SetSecurity, none),
            security_information: *security_information,
            security_descriptor: security_descriptor.clone(),
        }),
        RdpdrServerMessage::DeviceControl {
            device_id,
            file_id,
            io_control_code,
            input_buffer,
            output_buffer_length,
        } => ServerDriveIoRequest::DeviceControlRequest(DeviceControlRequest {
            header: header(*device_id, *file_id, MajorFunction::DeviceControl, none),
            output_buffer_length: *output_buffer_length,
            input_buffer_length: u32::try_from(input_buffer.len()).unwrap(),
            io_control_code: AnyIoCtlCode(*io_control_code),
        }),
    }
}

// oracle: spec MS-RDPEFS §2.2.1.4 - CompletionId is "a unique ID for each request", valid until its Device I/O Response
// is received.
// oracle: spec MS-RDPEFS §2.2.1.5 - a response's CompletionId "MUST match the CompletionId field in the
// DR_DEVICE_IOREQUEST header for the corresponding request".
#[test]
fn drive_request_completion_ids_tell_outstanding_requests_apart() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);

    let read_at = |server: &mut RdpdrServer, offset| {
        server
            .drive_request(RdpdrServerMessage::Read {
                device_id: 1,
                file_id: 7,
                length: 4,
                offset,
            })
            .unwrap()
    };
    let first = read_at(&mut server, 0);
    // A request sent through a `drive_*` method takes a CompletionId out of the same sequence.
    server.drive_close(1, 9).unwrap();
    let second = read_at(&mut server, 4);
    let third = read_at(&mut server, 8);

    assert_ne!(first.completion_id, second.completion_id);
    assert_ne!(first.completion_id, third.completion_id);
    assert_ne!(second.completion_id, third.completion_id);

    // The client answers in another order than the requests were sent, echoing the CompletionId each request carried on
    // the wire.
    for (request, data) in [(&third, b"cccc"), (&first, b"aaaa"), (&second, b"bbbb")] {
        let completion = encode_vec(&RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
            device_io_reply: some_completion(1, completion_id_of(&request.messages[0])),
            read_data: data.to_vec(),
        }))
        .unwrap();
        server.process(&completion).unwrap();
    }

    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().reads,
        vec![
            (third.completion_id, b"cccc".to_vec()),
            (first.completion_id, b"aaaa".to_vec()),
            (second.completion_id, b"bbbb".to_vec()),
        ]
    );
}

fn read_on(server: &mut RdpdrServer, device_id: u32) -> u32 {
    completion_id_of(&server.drive_read(device_id, 7, 4, 0).unwrap()[0])
}

fn read_completion(device_id: u32, completion_id: u32, data: &[u8]) -> Vec<u8> {
    encode_vec(&RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
        device_io_reply: some_completion(device_id, completion_id),
        read_data: data.to_vec(),
    }))
    .unwrap()
}

/// An active server over `backend`, and the lifecycle calls that backend receives, readable after the drop.
fn active_server(backend: TrackingServerBackend) -> (RdpdrServer, Arc<Mutex<Vec<ChannelEvent>>>) {
    let channel_events = Arc::clone(&backend.channel_events);
    let mut server = RdpdrServer::new(Box::new(backend));
    handshake_to_active(&mut server);
    (server, channel_events)
}

fn tracking_server() -> (RdpdrServer, Arc<Mutex<Vec<ChannelEvent>>>) {
    active_server(TrackingServerBackend::default())
}

// oracle: spec MS-RDPEFS §3.1.5.1 - "The CompletionId and DeviceId in the response MUST match the CompletionId and
// DeviceId of the request."
#[test]
fn a_completion_naming_another_device_does_not_answer_the_request() {
    let mut server = RdpdrServer::new(Box::new(TrackingServerBackend::default()));
    handshake_to_active(&mut server);
    // Both devices are announced, so each id in the completion is valid and only their pairing is wrong.
    announce_drive(&mut server, 1);
    announce_drive(&mut server, 2);
    let completion_id = read_on(&mut server, 1);

    server.process(&read_completion(2, completion_id, b"two")).unwrap();
    assert!(
        server
            .downcast_backend::<TrackingServerBackend>()
            .unwrap()
            .reads
            .is_empty()
    );

    // The request is still outstanding, so its own device's completion answers it.
    server.process(&read_completion(1, completion_id, b"one")).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().reads,
        [(completion_id, b"one".to_vec())]
    );
}

// oracle: spec MS-RDPEFS §3.2.5.2.2 - after the client removes a device, "Any requests to that device after sending
// this message MUST be considered invalid and the request will be discarded".
// oracle: spec MS-RDPEFS §3.3.5.2.2 - the server removes the device's file system driver, so nothing is left to use a
// completion of a request outstanding on it.
// oracle: spec MS-RDPEFS §3.1.5.1 - "In case of sudden termination of the underlying transport, all outstanding
// requests against the file system drivers are completed on both sides."
// oracle: mutant reporting a removed device's requests before its removal, again at drop, or after close.
#[test]
fn removing_a_device_reports_its_outstanding_requests_abandoned() {
    let (mut server, channel_events) = tracking_server();
    announce_drive(&mut server, 1);
    announce_drive(&mut server, 2);
    let read = read_on(&mut server, 1);
    let other_device = read_on(&mut server, 2);
    let close = completion_id_of(&server.drive_close(1, 7).unwrap()[0]);

    let remove = encode_vec(&RdpdrPdu::ClientDeviceListRemove(ClientDeviceListRemove {
        device_list: vec![1],
    }))
    .unwrap();
    server.process(&remove).unwrap();
    // The device that stays still has its requests answered.
    server.process(&read_completion(2, other_device, b"two")).unwrap();
    assert_eq!(
        server.downcast_backend::<TrackingServerBackend>().unwrap().reads,
        [(other_device, b"two".to_vec())]
    );
    let left_at_drop = read_on(&mut server, 2);
    drop(server);

    let mut abandoned_by_removal = vec![read, close];
    abandoned_by_removal.sort_unstable();
    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(
        channel_events,
        [
            ChannelEvent::Removed(vec![1]),
            ChannelEvent::Abandoned(abandoned_by_removal),
            ChannelEvent::Abandoned(vec![left_at_drop]),
            ChannelEvent::Closed,
        ]
    );
}

// oracle: spec MS-RDPEFS §3.2.5.2.2 - after the client removes a device, "Any requests to that device after sending
// this message MUST be considered invalid and the request will be discarded".
// oracle: spec MS-RDPEFS §3.3.5.2.2 - the server removes the device's file system driver, so nothing is left to use a
// completion of a request outstanding on it.
// oracle: mutant dispatching the completion of a request that its device's removal abandoned, or reporting that request
// again afterwards.
#[test]
fn a_completion_arriving_after_its_request_was_abandoned_is_ignored() {
    let (mut server, channel_events) = tracking_server();
    announce_drive(&mut server, 1);
    let read = read_on(&mut server, 1);
    let remove = encode_vec(&RdpdrPdu::ClientDeviceListRemove(ClientDeviceListRemove {
        device_list: vec![1],
    }))
    .unwrap();
    server.process(&remove).unwrap();

    server.process(&read_completion(1, read, b"late")).unwrap();
    assert!(
        server
            .downcast_backend::<TrackingServerBackend>()
            .unwrap()
            .reads
            .is_empty()
    );
    drop(server);

    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(
        channel_events,
        [
            ChannelEvent::Removed(vec![1]),
            ChannelEvent::Abandoned(vec![read]),
            ChannelEvent::Closed,
        ]
    );
}

/// An active server whose backend refuses to release devices.
fn refusing_server() -> (RdpdrServer, Arc<Mutex<Vec<ChannelEvent>>>) {
    active_server(TrackingServerBackend {
        reject_removal: true,
        ..Default::default()
    })
}

// oracle: spec MS-RDPEFS §3.1.5.1 - "In case of sudden termination of the underlying transport, all outstanding
// requests against the file system drivers are completed on both sides."
// oracle: mutant reporting a removed device's requests although the backend refused the removal.
#[test]
fn a_refused_removal_leaves_its_requests_for_the_drop() {
    let (mut server, channel_events) = refusing_server();
    announce_drive(&mut server, 1);
    let read = read_on(&mut server, 1);

    let remove = encode_vec(&RdpdrPdu::ClientDeviceListRemove(ClientDeviceListRemove {
        device_list: vec![1],
    }))
    .unwrap();
    assert!(server.process(&remove).is_err());
    let before_drop = channel_events.lock().unwrap().clone();
    assert!(before_drop.is_empty());
    drop(server);

    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(
        channel_events,
        [ChannelEvent::Abandoned(vec![read]), ChannelEvent::Closed]
    );
}

// oracle: spec MS-RDPEFS §3.1.5.1 - "In case of sudden termination of the underlying transport, all outstanding
// requests against the file system drivers are completed on both sides."
// oracle: mutant reporting the outstanding requests although the backend refused the restart.
#[test]
fn a_refused_restart_leaves_its_requests_for_the_drop() {
    let (mut server, channel_events) = refusing_server();
    announce_drive(&mut server, 1);
    let read = read_on(&mut server, 1);

    assert!(server.process(&duplicate_announce_reply()).is_err());
    let before_drop = channel_events.lock().unwrap().clone();
    assert!(before_drop.is_empty());
    drop(server);

    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(
        channel_events,
        [ChannelEvent::Abandoned(vec![read]), ChannelEvent::Closed]
    );
}

// oracle: mutant reporting abandoned requests in another order than ascending CompletionId.
#[test]
fn abandoned_requests_are_reported_in_ascending_order() {
    let (mut server, channel_events) = tracking_server();
    for device_id in 1..=3 {
        announce_drive(&mut server, device_id);
    }
    let sent = (0..24u32)
        .map(|index| {
            let device_id = index % 3 + 1;
            (device_id, read_on(&mut server, device_id))
        })
        .collect::<Vec<_>>();
    let ascending_on = |devices: &[u32]| {
        let mut completion_ids = sent
            .iter()
            .filter(|(device_id, _)| devices.contains(device_id))
            .map(|(_, completion_id)| *completion_id)
            .collect::<Vec<_>>();
        completion_ids.sort_unstable();
        completion_ids
    };

    // One removal names two devices, the later one first.
    let remove = encode_vec(&RdpdrPdu::ClientDeviceListRemove(ClientDeviceListRemove {
        device_list: vec![2, 1],
    }))
    .unwrap();
    server.process(&remove).unwrap();
    drop(server);

    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(
        channel_events,
        [
            ChannelEvent::Removed(vec![2, 1]),
            ChannelEvent::Abandoned(ascending_on(&[1, 2])),
            ChannelEvent::Abandoned(ascending_on(&[3])),
            ChannelEvent::Closed,
        ]
    );
}

// oracle: mutant reporting an empty set of requests on a removal or at drop.
#[test]
fn nothing_outstanding_means_nothing_is_reported_abandoned() {
    let (mut server, channel_events) = tracking_server();
    announce_drive(&mut server, 1);
    let remove = encode_vec(&RdpdrPdu::ClientDeviceListRemove(ClientDeviceListRemove {
        device_list: vec![1],
    }))
    .unwrap();
    server.process(&remove).unwrap();
    drop(server);

    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(channel_events, [ChannelEvent::Removed(vec![1]), ChannelEvent::Closed]);
}

// oracle: mutant restarting the initialization sequence without telling the backend of the requests it discards.
#[test]
fn a_restarted_initialization_reports_every_outstanding_request_abandoned() {
    let (mut server, channel_events) = tracking_server();
    announce_drive(&mut server, 1);
    let mut outstanding = vec![read_on(&mut server, 1), read_on(&mut server, 1)];
    outstanding.sort_unstable();

    server.process(&duplicate_announce_reply()).unwrap();
    drop(server);

    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(
        channel_events,
        [
            ChannelEvent::Removed(vec![1]),
            ChannelEvent::Reinitialized(vec![1]),
            ChannelEvent::Abandoned(outstanding),
            ChannelEvent::Closed,
        ]
    );
}

// oracle: mutant dropping a request whose completion fails to decode without reporting it, or reporting it twice.
#[test]
fn a_completion_that_fails_to_decode_reports_its_request_abandoned() {
    let (mut server, channel_events) = tracking_server();
    let completion_id = read_on(&mut server, 1);
    // The completion's Length now exceeds the data that follows it.
    let mut completion = read_completion(1, completion_id, b"four");
    completion.pop();

    assert!(server.process(&completion).is_err());
    drop(server);

    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(
        channel_events,
        [ChannelEvent::Abandoned(vec![completion_id]), ChannelEvent::Closed]
    );
}

// oracle: spec MS-RDPEFS §3.1.5.1 - "In case of sudden termination of the underlying transport, all outstanding
// requests against the file system drivers are completed on both sides."
// oracle: mutant reporting an answered request, or reporting after close.
#[test]
fn dropping_the_server_reports_outstanding_requests_abandoned_and_closes_the_backend() {
    let (mut server, channel_events) = tracking_server();
    let answered = read_on(&mut server, 1);
    let outstanding = read_on(&mut server, 1);
    server.process(&read_completion(1, answered, b"one")).unwrap();

    drop(server);

    let channel_events = channel_events.lock().unwrap().clone();
    assert_eq!(
        channel_events,
        [ChannelEvent::Abandoned(vec![outstanding]), ChannelEvent::Closed]
    );
}

// oracle: mutant skipping the close of a channel that never started, or reporting an empty set of requests.
#[test]
fn dropping_a_server_that_never_started_only_closes_the_backend() {
    let backend = TrackingServerBackend::default();
    let channel_events = Arc::clone(&backend.channel_events);

    drop(RdpdrServer::new(Box::new(backend)));

    assert_eq!(*channel_events.lock().unwrap(), [ChannelEvent::Closed]);
}

// oracle: mutant calling the backend while a panic unwinds, where a second panic in a callback aborts the process.
#[test]
fn dropping_the_server_while_a_panic_unwinds_leaves_the_backend_alone() {
    let (mut server, channel_events) = tracking_server();
    read_on(&mut server, 1);

    let unwound = std::panic::catch_unwind(AssertUnwindSafe(move || {
        let _server = server;
        panic!("the connection task panics");
    }));

    assert!(unwound.is_err());
    assert!(channel_events.lock().unwrap().is_empty());
}
