//! Oracles.
//!
//! Oracles take a test case and determine whether we have a bug. For example,
//! one of the simplest oracles is to take a RDP PDU as our input test case,
//! encode and decode it, and (implicitly) check that no assertions
//! failed or segfaults happened. A more complicated oracle might compare the
//! result of two different implementations for the same thing, and
//! make sure that the two executions are observably identical (differential fuzzing).
//!
//! When an oracle finds a bug, it should report it to the fuzzing engine by
//! panicking.

use crate::generators::BitmapInput;

// Bulk decompression oracles. Each target is algorithm-pinned so libFuzzer
// can build a per-algorithm corpus. The `flags` byte uses the bit layout
// from `ironrdp-bulk::flags`: low nibble selects the algorithm (per
// `CompressionType::from_flags`), `PACKET_COMPRESSED (0x20)` gates whether
// the decompressor will actually run (otherwise it returns the source slice
// unchanged).

pub fn bulk_decompress_mppc(data: &[u8]) {
    use ironrdp_bulk::{BulkCompressor, CompressionType, flags};

    // First byte selects RDP4 (low bit clear) vs RDP5 (low bit set) so a
    // single corpus exercises both MPPC modes via libFuzzer mutation across
    // the byte boundary.
    let Some((mode_byte, payload)) = data.split_first() else {
        return;
    };
    let (comp_type, algo_bits) = if mode_byte & 0x01 == 0 {
        (CompressionType::Rdp4, 0x00)
    } else {
        (CompressionType::Rdp5, 0x01)
    };
    let mut bulk = BulkCompressor::new(comp_type);
    let _ = bulk.decompress(payload, flags::PACKET_COMPRESSED | algo_bits);
}

pub fn bulk_decompress_ncrush(data: &[u8]) {
    use ironrdp_bulk::{BulkCompressor, CompressionType, flags};

    let mut bulk = BulkCompressor::new(CompressionType::Rdp6);
    let _ = bulk.decompress(data, flags::PACKET_COMPRESSED | 0x02);
}

pub fn bulk_decompress_xcrush(data: &[u8]) {
    use ironrdp_bulk::{BulkCompressor, CompressionType, flags};

    let mut bulk = BulkCompressor::new(CompressionType::Rdp61);
    let _ = bulk.decompress(data, flags::PACKET_COMPRESSED | 0x03);
}

/// RDP 8.0 decompressor used by the dynamic virtual channels, checked against the
/// graphics pipeline's ZGFX decoder on the same input. `ironrdp-bulk` also accepts
/// RDP 8.0 Lite segments, so it may decode inputs the graphics decoder rejects. The other
/// way around, it only rejects match-length prefixes that MS-RDPEGFX reserves. The RDP 8.0
/// Lite profile, used by DVCs, must decode whatever it accepts exactly like the RDP 8.0 one.
///
/// # Panics
///
/// Panics (reporting the bug to libFuzzer) when the graphics decoder accepts an input that
/// `ironrdp-bulk` rejects or decodes to different bytes, or when the Lite profile accepts an
/// input that the RDP 8.0 profile rejects or decodes to different bytes.
#[expect(clippy::panic, reason = "panic is the libFuzzer bug-reporting mechanism")]
pub fn bulk_decompress_rdp8(data: &[u8]) {
    use ironrdp_bulk::rdp8::{Rdp8Decompressor, Rdp8Error};
    use ironrdp_graphics::zgfx::Decompressor;

    let mut reference = Vec::new();
    let reference_result = Decompressor::new().decompress(data, &mut reference);

    let mut output = Vec::new();
    let result = Rdp8Decompressor::new().decompress(data, &mut output);

    // The RDP 8.0 Lite profile only narrows the limits of the RDP 8.0 one, and both start
    // from a zeroed history, so whatever Lite accepts must decode identically there.
    let mut lite_output = Vec::new();
    if Rdp8Decompressor::new_lite().decompress(data, &mut lite_output).is_ok() {
        match &result {
            Ok(_) if lite_output == output => {}
            Ok(_) => panic!("RDP 8.0 Lite and RDP 8.0 profiles disagree on the output"),
            Err(e) => panic!("RDP 8.0 profile rejected input the Lite profile accepts: {e}"),
        }
    }

    if reference_result.is_ok() {
        match result {
            Ok(_) if output == reference => {}
            Ok(_) => panic!("RDP 8.0 decompressors disagree on the output"),
            // The graphics decoder also accepts match-length prefixes that MS-RDPEGFX reserves.
            Err(Rdp8Error::MatchLengthTooLarge) => {}
            Err(e) => panic!("ironrdp-bulk rejected input the graphics decoder accepts: {e}"),
        }
    }
}

/// Round-trip oracle: compress uncompressed input then decompress the result,
/// assert byte-equality with the original. `BulkCompressor` holds both halves;
/// a fresh compressor and decompressor are constructed per call to avoid
/// sliding-window state leaking between fuzz iterations.
///
/// # Panics
///
/// Panics (reporting the bug to libFuzzer) when:
/// - `decompress` returns `Err` on input that `compress` just produced
///   (asymmetric compress/decompress bug), or
/// - the decompressed output does not equal the original input
///   (silent corruption bug in either half).
#[expect(clippy::panic, reason = "panic is the libFuzzer bug-reporting mechanism")]
pub fn bulk_round_trip(data: &[u8]) {
    use ironrdp_bulk::{BulkCompressor, CompressionType, flags};

    // First byte selects algorithm; remaining bytes are the uncompressed input.
    let Some((algo_byte, src)) = data.split_first() else {
        return;
    };
    let algo = match algo_byte & 0x03 {
        0x00 => CompressionType::Rdp4,
        0x01 => CompressionType::Rdp5,
        0x02 => CompressionType::Rdp6,
        _ => CompressionType::Rdp61,
    };

    let mut sender = BulkCompressor::new(algo);
    let Ok((compressed_size, compress_flags)) = sender.compress(src) else {
        return;
    };
    // Per `BulkCompressor::compress`'s contract, when `PACKET_COMPRESSED` is
    // cleared the caller transmits `src` unchanged; the output buffer holds
    // no meaningful data in that case. Selecting the wire payload here
    // exercises both the real compressed path and the decompressor's
    // pass-through branch on incompressible inputs.
    let payload = if compress_flags & flags::PACKET_COMPRESSED == 0 {
        src
    } else {
        sender.compressed_data(compressed_size)
    };

    let mut receiver = BulkCompressor::new(algo);
    let decompressed = receiver
        .decompress(payload, compress_flags)
        .unwrap_or_else(|e| panic!("bulk round-trip decompress failed for {algo:?}: {e:?}"));
    assert_eq!(decompressed, src, "bulk round-trip byte-equality failed for {algo:?}",);
}

pub fn pdu_decode(data: &[u8]) {
    use ironrdp_core::decode;
    use ironrdp_egfx::pdu::{
        Avc420BitmapStream, Avc444BitmapStream, CacheToSurfacePdu, Color, GfxPdu, Point, QuantQuality,
        RawCapabilitySet as EgfxRawCapabilitySet,
    };
    use ironrdp_pdu::mcs::{ConnectInitial, ConnectResponse, McsMessage};
    use ironrdp_pdu::nego::{ConnectionConfirm, ConnectionRequest};
    use ironrdp_pdu::rdp::{
        ClientInfoPdu, capability_sets, headers, multitransport, rdstls, server_error_info, server_license,
        server_notifications, server_redirection, vc,
    };
    use ironrdp_pdu::x224::X224;
    use ironrdp_pdu::{bitmap, codecs, fast_path, gcc, input, pcb, surface_commands};

    let _ = decode::<X224<ConnectionRequest>>(data);
    let _ = decode::<X224<ConnectionConfirm>>(data);
    let _ = decode::<X224<McsMessage<'_>>>(data);
    let _ = decode::<ConnectInitial>(data);
    let _ = decode::<ConnectResponse>(data);
    let _ = decode::<ClientInfoPdu>(data);
    let _ = decode::<capability_sets::CapabilitySet>(data);
    let _ = decode::<headers::ShareControlHeader>(data);
    let _ = decode::<pcb::PreconnectionBlob>(data);
    let _ = decode::<server_error_info::ServerSetErrorInfoPdu>(data);
    let _ = decode::<server_notifications::SetKeyboardIndicatorsPdu>(data);
    let _ = decode::<server_notifications::SetKeyboardImeStatusPdu>(data);
    let _ = decode::<server_notifications::PlaySoundPdu>(data);
    let _ = decode::<server_notifications::StatusInfoPdu>(data);
    let _ = decode::<server_redirection::ServerRedirectionPdu>(data);
    let _ = decode::<server_redirection::StandardSecurityServerRedirection>(data);
    let _ = decode::<rdstls::RdstlsCapabilities>(data);
    let _ = decode::<rdstls::RdstlsPasswordAuthenticationRequest>(data);
    let _ = decode::<rdstls::RdstlsAuthenticationResponse>(data);

    let _ = decode::<gcc::ClientGccBlocks>(data);
    let _ = decode::<gcc::ServerGccBlocks>(data);
    let _ = decode::<gcc::ClientClusterData>(data);
    let _ = decode::<gcc::ConferenceCreateRequest>(data);
    let _ = decode::<gcc::ConferenceCreateResponse>(data);

    // The client answers a license request with either reply, both encrypting with the public key from the server's
    // certificate.
    if let Ok(server_license::LicensePdu::ServerLicenseRequest(license_request)) =
        decode::<server_license::LicensePdu>(data)
    {
        let _ = server_license::ClientNewLicenseRequest::from_server_license_request(
            &license_request,
            &[0; 32],
            &[0; 48],
            "user",
            "machine",
        );
        let _ = server_license::ClientLicenseInfo::from_server_license_request(
            &license_request,
            &[0; 32],
            &[0; 48],
            [0; 4],
            Vec::new(),
        );
    }

    // Post-licensing multitransport bootstrapping: the connector try-decodes
    // arbitrary server bytes as a request to distinguish it from Demand Active.
    let _ = decode::<multitransport::MultitransportRequestPdu>(data);
    let _ = decode::<multitransport::MultitransportResponsePdu>(data);

    let _ = decode::<vc::ChannelPduHeader>(data);

    let _ = decode::<fast_path::FastPathHeader>(data);
    let _ = decode::<fast_path::FastPathUpdatePdu<'_>>(data);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::Orders);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::Bitmap);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::Palette);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::Synchronize);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::SurfaceCommands);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::HiddenPointer);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::DefaultPointer);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::PositionPointer);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::ColorPointer);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::CachedPointer);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::NewPointer);
    let _ = fast_path::FastPathUpdate::decode_with_code(data, fast_path::UpdateCode::LargePointer);

    let _ = decode::<surface_commands::SurfaceCommand<'_>>(data);
    let _ = decode::<surface_commands::SurfaceBitsPdu<'_>>(data);
    let _ = decode::<surface_commands::FrameMarkerPdu>(data);
    let _ = decode::<surface_commands::ExtendedBitmapDataPdu<'_>>(data);
    let _ = decode::<surface_commands::BitmapDataHeader>(data);

    let _ = decode::<codecs::rfx::Block<'_>>(data);

    let _ = decode::<input::InputEventPdu>(data);
    let _ = decode::<input::InputEvent>(data);

    let _ = decode::<bitmap::rdp6::BitmapStream<'_>>(data);

    let _ = decode::<ironrdp_cliprdr::pdu::ClipboardPdu<'_>>(data);
    let _ = decode::<ironrdp_cliprdr::pdu::PackedFileList>(data);
    let _ = decode::<ironrdp_cliprdr::pdu::FileContentsRequest>(data);
    let _ = decode::<ironrdp_cliprdr::pdu::FileContentsResponse<'_>>(data);

    let _ = decode::<ironrdp_rdpdr::pdu::RdpdrPdu>(data);
    let _ = decode::<ironrdp_rdpdr::pdu::epc::PrinterCacheData>(data);
    let _ = decode::<ironrdp_rdpdr::pdu::epc::PrinterUsingXps>(data);
    let _ = ironrdp_rdpdr::pdu::epc::PrinterAnnounce::decode_device_data(data);

    let _ = decode::<ironrdp_displaycontrol::pdu::DisplayControlPdu>(data);
    let _ = decode::<ironrdp_rdpel::pdu::LocationPdu>(data);
    let _ = decode::<ironrdp_rdpet::pdu::TelemetryPdu>(data);
    let _ = decode::<ironrdp_rdpemsc::pdu::MouseCursorPdu>(data);
    let _ = decode::<ironrdp_gfxredir::pdu::GfxRedirPdu>(data);
    let _ = decode::<ironrdp_rdpetxt::pdu::ServerPdu>(data);
    let _ = decode::<ironrdp_rdpetxt::pdu::ClientPdu>(data);
    let _ = decode::<ironrdp_rdpadrv::pdu::AudioLevelPdu>(data);
    let _ = decode::<ironrdp_rdpadrv::pdu::DriveLetterPdu>(data);
    let _ = decode::<ironrdp_rdpeci::pdu::CoreInputPdu>(data);
    let _ = decode::<ironrdp_rdpepnp::pdu::info::PnpInfoPdu>(data);
    let _ = decode::<ironrdp_rdpepnp::pdu::io::ServerIoPdu>(data);
    let _ = decode::<ironrdp_rdpepnp::pdu::io::CapabilitiesReply>(data);
    let _ = decode::<ironrdp_rdpepnp::pdu::io::CreateFileReply>(data);
    let _ = decode::<ironrdp_rdpepnp::pdu::io::ReadReply>(data);
    let _ = decode::<ironrdp_rdpepnp::pdu::io::WriteReply>(data);
    let _ = decode::<ironrdp_rdpepnp::pdu::io::IoControlReply>(data);
    let _ = decode::<ironrdp_rdpepnp::pdu::io::CustomEvent>(data);
    let _ = decode::<ironrdp_w365::vdcswitch::pdu::VdcSwitchPdu>(data);
    let _ = decode::<ironrdp_w365::battery::BatteryPdu>(data);
    let _ = decode::<ironrdp_w365::power_request::PowerRequestPdu>(data);
    let _ = decode::<ironrdp_w365::screen_capture::ScreenCapturePdu>(data);
    let _ = decode::<ironrdp_rdpaudio::enumerator::ServerDeviceEnumeratorPdu>(data);
    let _ = decode::<ironrdp_rdpaudio::enumerator::ClientDeviceEnumeratorPdu>(data);
    let _ = decode::<ironrdp_rdpaudio::input::SetCaptureDevicePdu>(data);
    let _ = decode::<ironrdp_rdpaudio::output::SetPlaybackDevicePdu>(data);
    let _ = decode::<ironrdp_rdpev::pdu::ServerPdu>(data);
    let _ = decode::<ironrdp_mmr::msg::MmrMessage>(data);
    let _ = decode::<ironrdp_mmr::remoting::MediaFrame>(data);
    let _ = decode::<ironrdp_rdptwain::pdu::TwainChannelPdu>(data);
    let _ = decode::<ironrdp_rdptwain::twain::TwainRequest>(data);
    let _ = decode::<ironrdp_rdptwain::twain::TwainResponse>(data);
    let _ = decode::<ironrdp_rdsext::monitor_config::pdu::MonitorConfigPdu>(data);
    let _ = decode::<ironrdp_rdsext::named_pipe::pdu::NamedPipePdu>(data);
    let _ = decode::<ironrdp_rdsext::notify::NotifyPdu>(data);
    let _ = decode::<ironrdp_rdsext::remoteapp_aux::RemoteAppAuxPdu>(data);
    let _ = decode::<ironrdp_rdsext::shell_execute::ShellExecutePdu>(data);
    let _ = decode::<ironrdp_rail::dvc::CapsAdvertisePdu>(data);
    let _ = decode::<ironrdp_rail::dvc::CapsConfirmPdu>(data);
    let _ = decode::<ironrdp_rail::dvc::V2CapsAdvertisePdu>(data);
    let _ = decode::<ironrdp_rail::dvc::V2CapsConfirmPdu>(data);
    let _ = decode::<ironrdp_teamsredir::webrtc::RpcRequest>(data);
    let _ = decode::<ironrdp_teamsredir::webrtc::RpcResponse>(data);
    let _ = decode::<ironrdp_teamsredir::webrtc::RpcEvent>(data);
    let _ = decode::<ironrdp_teamsredir::slimcore::ServerMessage>(data);
    let _ = decode::<ironrdp_teamsredir::webview::ServerMessage>(data);
    let _ = decode::<ironrdp_rdpexps::pdu::ticket::TicketRequest>(data);
    let _ = decode::<ironrdp_rdpexps::pdu::driver::DriverRequest>(data);
    let _ = decode::<ironrdp_rdpexps::pdu::driver::CallbackResponse>(data);
    let _ = decode::<ironrdp_rdpexps::pdu::InterfaceRelease>(data);
    if let Some((&function_id, data)) = data.split_first() {
        let function_id = 0x100 + u32::from(function_id & 0x0F);
        let _ = ironrdp_rdpexps::pdu::ticket::TicketResponse::decode_reply(
            function_id,
            &mut ironrdp_core::ReadCursor::new(data),
        );
        let _ = ironrdp_rdpexps::pdu::driver::DriverResponse::decode_reply(
            function_id,
            &mut ironrdp_core::ReadCursor::new(data),
        );
    }
    let _ = decode::<ironrdp_rdpear::AuthRedirectionPdu>(data);
    let _ = decode::<ironrdp_rdpear::RemoteGuardInnerPacket<'_>>(data);
    let _ = decode::<ironrdp_rdpear::ndr::KerberosRequest>(data);
    let _ = decode::<ironrdp_rdpear::ndr::KerberosResponse>(data);
    let _ = decode::<ironrdp_rdpear::ndr::NtlmRequest>(data);
    let _ = decode::<ironrdp_rdpear::ndr::NtlmResponse>(data);

    let _ = decode::<ironrdp_rdpsnd::pdu::ServerAudioOutputPdu<'_>>(data);
    let _ = decode::<ironrdp_rdpsnd::pdu::ClientAudioOutputPdu>(data);
    let _ = decode::<ironrdp_rdpsnd::pdu::ServerAudioDatagram<'_>>(data);

    let _ = decode::<GfxPdu>(data);
    let _ = decode::<CacheToSurfacePdu>(data);
    let _ = decode::<EgfxRawCapabilitySet>(data);
    let _ = decode::<Avc420BitmapStream<'_>>(data);
    let _ = decode::<Avc444BitmapStream<'_>>(data);
    let _ = decode::<QuantQuality>(data);
    let _ = decode::<Point>(data);
    let _ = decode::<Color>(data);
}

/// Helper for [`pdu_round_trip`].
///
/// Exercises `decode` → `encode_vec` → re-`decode` → re-`encode_vec`.
///
/// A failing `decode` of the fuzzer's input is expected and skipped, and a
/// failing `encode` is tolerated because several `ironrdp-pdu` types return
/// `"Encoding not implemented"` for variants the decoder still accepts.
///
/// A *successful* encode is asserted to be re-decodable, because at that point the
/// bytes were produced by this crate from a state this crate accepted. Emitting
/// bytes we cannot read back is an encoder/decoder disagreement, and on the wire
/// that is a peer refusing our PDU.
///
/// Byte stability across the round trip is deliberately NOT asserted. Several
/// decoders normalise: `LogonInfoVersion1` reads `domainNameSize`, range-checks it,
/// and then keeps only the trimmed string, so a PDU whose size field disagrees with
/// its own padding cannot re-encode to identical bytes no matter how correct both
/// halves are. That is a property of types that discard redundant wire fields, not
/// a defect, so asserting it would report design as breakage.
macro_rules! pdu_round_trip_one {
    ($data:expr, $ty:ty) => {{
        if let Ok(pdu) = ironrdp_core::decode::<$ty>($data) {
            if let Ok(encoded) = ironrdp_core::encode_vec(&pdu) {
                if let Err(e) = ironrdp_core::decode::<$ty>(&encoded) {
                    panic!(
                        "{}: encoded {} bytes that failed to decode again: {e}",
                        stringify!($ty),
                        encoded.len(),
                    );
                }
            }
        }
    }};
}

/// Round-trip oracle: for each PDU type, exercise the
/// `decode` → `encode_vec` → re-`decode` pipeline.
///
/// The property tested is *no internal panic from inside the encoder or
/// decoder when fed a decoder-accepted input through both directions of the
/// round-trip*. Asymmetric `Err` returns (decoder accepts something the
/// encoder reports as `"Encoding not implemented"`, or vice-versa) are not
/// in scope: those are tolerated incomplete-impl cases tracked separately.
///
/// What this catches:
///
/// - `unreachable!()` reached during encoding of a valid decoded state (i.e.
///   the encoder's match arms are missing a variant the decoder produces).
/// - Integer overflow / index-out-of-bounds inside the encoder on
///   decoder-accepted inputs.
/// - Panics in the decoder when fed encoder-produced bytes (re-decode path).
///
/// - An encoder that emits bytes it cannot read back.
///
/// What this does NOT catch:
///
/// - Encode returning `Err`. Many PDU types intentionally return errors for
///   partially-implemented variants; exercising them is the encoder
///   developer's responsibility, not this oracle's.
///
/// Re-decode returning `Err` used to be excluded here, on the grounds that an
/// encode/decode disagreement is not a memory-safety bug and could be tracked
/// separately. In practice it was not: the `BandwidthMeasureStop` asymmetry
/// fixed in the preceding commit went unnoticed because nothing asserted this,
/// and it was found by hand while writing an unrelated test. Emitting bytes we
/// cannot read back is a real defect on the wire, so it is asserted now.
///
/// Initial type coverage mirrors `pdu_decode` so the same corpus feeds both
/// oracles. As new PDU types gain `Encode` impls, they auto-extend coverage
/// here when added to the macro list below.
pub fn pdu_round_trip(data: &[u8]) {
    use ironrdp_pdu::mcs::{ConnectInitial, ConnectResponse, McsMessage};
    use ironrdp_pdu::nego::{ConnectionConfirm, ConnectionRequest};
    use ironrdp_pdu::rdp::capability_sets::CapabilitySet;
    use ironrdp_pdu::rdp::headers::ShareControlHeader;
    use ironrdp_pdu::rdp::{
        self, ClientInfoPdu, multitransport, rdstls, server_error_info, server_license, server_redirection, vc,
    };
    use ironrdp_pdu::x224::X224;
    use ironrdp_pdu::{bitmap, codecs, fast_path, gcc, input, pcb, surface_commands, window};

    // Connection-time PDUs
    pdu_round_trip_one!(data, X224<ConnectionRequest>);
    pdu_round_trip_one!(data, X224<ConnectionConfirm>);
    pdu_round_trip_one!(data, X224<McsMessage<'_>>);
    pdu_round_trip_one!(data, ConnectInitial);
    pdu_round_trip_one!(data, ConnectResponse);
    pdu_round_trip_one!(data, ClientInfoPdu);
    pdu_round_trip_one!(data, pcb::PreconnectionBlob);
    pdu_round_trip_one!(data, server_error_info::ServerSetErrorInfoPdu);
    pdu_round_trip_one!(data, rdp::server_notifications::SetKeyboardIndicatorsPdu);
    pdu_round_trip_one!(data, rdp::server_notifications::SetKeyboardImeStatusPdu);
    pdu_round_trip_one!(data, rdp::server_notifications::PlaySoundPdu);
    pdu_round_trip_one!(data, rdp::server_notifications::StatusInfoPdu);
    pdu_round_trip_one!(data, server_redirection::ServerRedirectionPdu);
    pdu_round_trip_one!(data, server_redirection::StandardSecurityServerRedirection);
    pdu_round_trip_one!(data, rdstls::RdstlsCapabilities);
    pdu_round_trip_one!(data, rdstls::RdstlsPasswordAuthenticationRequest);
    pdu_round_trip_one!(data, rdstls::RdstlsAuthenticationResponse);

    // Capability sharing
    pdu_round_trip_one!(data, CapabilitySet);
    pdu_round_trip_one!(data, ShareControlHeader);

    // GCC blocks and conference creation
    pdu_round_trip_one!(data, gcc::ClientGccBlocks);
    pdu_round_trip_one!(data, gcc::ServerGccBlocks);
    pdu_round_trip_one!(data, gcc::ClientClusterData);
    pdu_round_trip_one!(data, gcc::ConferenceCreateRequest);
    pdu_round_trip_one!(data, gcc::ConferenceCreateResponse);

    // Licensing
    pdu_round_trip_one!(data, server_license::LicensePdu);

    // Multitransport bootstrapping (server request / client response)
    pdu_round_trip_one!(data, multitransport::MultitransportRequestPdu);
    pdu_round_trip_one!(data, multitransport::MultitransportResponsePdu);

    // Virtual channel header
    pdu_round_trip_one!(data, vc::ChannelPduHeader);

    // Fast-path framing
    pdu_round_trip_one!(data, fast_path::FastPathHeader);
    pdu_round_trip_one!(data, fast_path::FastPathUpdatePdu<'_>);

    // Surface commands
    pdu_round_trip_one!(data, surface_commands::SurfaceCommand<'_>);
    pdu_round_trip_one!(data, window::WindowingOrder);
    pdu_round_trip_one!(data, surface_commands::SurfaceBitsPdu<'_>);
    pdu_round_trip_one!(data, surface_commands::FrameMarkerPdu);
    pdu_round_trip_one!(data, surface_commands::ExtendedBitmapDataPdu<'_>);
    pdu_round_trip_one!(data, surface_commands::BitmapDataHeader);

    // Network auto-detect. The `BandwidthMeasureStop` encode/decode asymmetry fixed in
    // the preceding commit lives here; with the re-decode assertion above, this coverage
    // is what would have caught it.
    pdu_round_trip_one!(data, rdp::autodetect::AutoDetectReqPdu);
    pdu_round_trip_one!(data, rdp::autodetect::AutoDetectRspPdu);

    // Codecs
    pdu_round_trip_one!(data, codecs::rfx::Block<'_>);

    // Input
    pdu_round_trip_one!(data, input::InputEventPdu);
    pdu_round_trip_one!(data, input::InputEvent);

    // Bitmap RDP6
    pdu_round_trip_one!(data, bitmap::rdp6::BitmapStream<'_>);

    // Clipboard
    pdu_round_trip_one!(data, ironrdp_cliprdr::pdu::ClipboardPdu<'_>);
    pdu_round_trip_one!(data, ironrdp_cliprdr::pdu::PackedFileList);
    pdu_round_trip_one!(data, ironrdp_cliprdr::pdu::FileContentsRequest);
    pdu_round_trip_one!(data, ironrdp_cliprdr::pdu::FileContentsResponse<'_>);

    // RDPDR
    pdu_round_trip_one!(data, ironrdp_rdpdr::pdu::RdpdrPdu);
    pdu_round_trip_one!(data, ironrdp_rdpdr::pdu::epc::PrinterCacheData);
    pdu_round_trip_one!(data, ironrdp_rdpdr::pdu::epc::PrinterUsingXps);

    // Display control
    pdu_round_trip_one!(data, ironrdp_displaycontrol::pdu::DisplayControlPdu);

    // Core input
    pdu_round_trip_one!(data, ironrdp_rdpeci::pdu::CoreInputPdu);

    // Location
    pdu_round_trip_one!(data, ironrdp_rdpel::pdu::LocationPdu);

    // Telemetry
    pdu_round_trip_one!(data, ironrdp_rdpet::pdu::TelemetryPdu);

    // Mouse cursor
    pdu_round_trip_one!(data, ironrdp_rdpemsc::pdu::MouseCursorPdu);

    // RemoteApp graphics redirection
    pdu_round_trip_one!(data, ironrdp_gfxredir::pdu::GfxRedirPdu);

    // Text input
    pdu_round_trip_one!(data, ironrdp_rdpetxt::pdu::ServerPdu);
    pdu_round_trip_one!(data, ironrdp_rdpetxt::pdu::ClientPdu);

    // Plug and Play device redirection
    pdu_round_trip_one!(data, ironrdp_rdpepnp::pdu::info::PnpInfoPdu);
    pdu_round_trip_one!(data, ironrdp_rdpepnp::pdu::io::ServerIoPdu);
    pdu_round_trip_one!(data, ironrdp_rdpepnp::pdu::io::CapabilitiesReply);
    pdu_round_trip_one!(data, ironrdp_rdpepnp::pdu::io::CreateFileReply);
    pdu_round_trip_one!(data, ironrdp_rdpepnp::pdu::io::ReadReply);
    pdu_round_trip_one!(data, ironrdp_rdpepnp::pdu::io::WriteReply);
    pdu_round_trip_one!(data, ironrdp_rdpepnp::pdu::io::IoControlReply);
    pdu_round_trip_one!(data, ironrdp_rdpepnp::pdu::io::CustomEvent);
    pdu_round_trip_one!(data, ironrdp_rdpear::AuthRedirectionPdu);
    pdu_round_trip_one!(data, ironrdp_rdpear::RemoteGuardInnerPacket<'_>);
    rdpear_ndr_round_trip(data);

    // Audio level and drive letter persistence
    pdu_round_trip_one!(data, ironrdp_rdpadrv::pdu::AudioLevelPdu);
    pdu_round_trip_one!(data, ironrdp_rdpadrv::pdu::DriveLetterPdu);

    // Virtual desktop control
    pdu_round_trip_one!(data, ironrdp_w365::vdcswitch::pdu::VdcSwitchPdu);

    // Windows 365 device redirection
    pdu_round_trip_one!(data, ironrdp_w365::battery::BatteryPdu);
    pdu_round_trip_one!(data, ironrdp_w365::power_request::PowerRequestPdu);
    pdu_round_trip_one!(data, ironrdp_w365::screen_capture::ScreenCapturePdu);
    pdu_round_trip_one!(data, ironrdp_rdpexps::pdu::ticket::TicketRequest);
    pdu_round_trip_one!(data, ironrdp_rdpexps::pdu::driver::DriverRequest);

    // Audio endpoint redirection
    pdu_round_trip_one!(data, ironrdp_rdpaudio::enumerator::ServerDeviceEnumeratorPdu);
    pdu_round_trip_one!(data, ironrdp_rdpaudio::enumerator::ClientDeviceEnumeratorPdu);
    pdu_round_trip_one!(data, ironrdp_rdpaudio::input::SetCaptureDevicePdu);
    pdu_round_trip_one!(data, ironrdp_rdpaudio::output::SetPlaybackDevicePdu);
    // TWAIN scanner redirection
    pdu_round_trip_one!(data, ironrdp_rdptwain::pdu::TwainChannelPdu);
    pdu_round_trip_one!(data, ironrdp_rdptwain::twain::TwainRequest);
    pdu_round_trip_one!(data, ironrdp_rdptwain::twain::TwainResponse);

    // Windows App RDS extension channels
    pdu_round_trip_one!(data, ironrdp_rdsext::monitor_config::pdu::MonitorConfigPdu);
    pdu_round_trip_one!(data, ironrdp_rdsext::named_pipe::pdu::NamedPipePdu);
    pdu_round_trip_one!(data, ironrdp_rdsext::notify::NotifyPdu);
    pdu_round_trip_one!(data, ironrdp_rdsext::remoteapp_aux::RemoteAppAuxPdu);
    pdu_round_trip_one!(data, ironrdp_rdsext::shell_execute::ShellExecutePdu);
    // TSMF video redirection
    pdu_round_trip_one!(data, ironrdp_rdpev::pdu::ServerPdu);
    // Azure Virtual Desktop multimedia redirection
    pdu_round_trip_one!(data, ironrdp_mmr::msg::MmrMessage);
    pdu_round_trip_one!(data, ironrdp_mmr::remoting::MediaFrame);

    // RAIL over dynamic channels
    pdu_round_trip_one!(data, ironrdp_rail::dvc::CapsAdvertisePdu);
    pdu_round_trip_one!(data, ironrdp_rail::dvc::CapsConfirmPdu);
    pdu_round_trip_one!(data, ironrdp_rail::dvc::V2CapsAdvertisePdu);
    pdu_round_trip_one!(data, ironrdp_rail::dvc::V2CapsConfirmPdu);

    // Teams media optimization
    pdu_round_trip_one!(data, ironrdp_teamsredir::webrtc::RpcRequest);
    pdu_round_trip_one!(data, ironrdp_teamsredir::webrtc::RpcResponse);
    pdu_round_trip_one!(data, ironrdp_teamsredir::webrtc::RpcEvent);
    pdu_round_trip_one!(data, ironrdp_teamsredir::slimcore::ServerMessage);
    pdu_round_trip_one!(data, ironrdp_teamsredir::webview::ServerMessage);

    // RDPSND
    pdu_round_trip_one!(data, ironrdp_rdpsnd::pdu::ServerAudioOutputPdu<'_>);
    pdu_round_trip_one!(data, ironrdp_rdpsnd::pdu::ClientAudioOutputPdu);
}

/// Bounded package-codec oracle; successful decodes must encode and preserve typed data in both byte orders.
pub fn rdpear_ndr_round_trip(data: &[u8]) {
    use ironrdp_rdpear::ndr::{
        Endianness, KerberosRequest, KerberosResponse, NdrLimits, NdrProfile, NtlmRequest, NtlmResponse,
    };

    let limits = NdrLimits {
        max_message_size: 65536,
        max_allocation: 262144,
        max_elements: 16384,
    };
    macro_rules! check {
        ($ty:ty) => {
            for profile in [NdrProfile::Published, NdrProfile::WindowsNative] {
                if let Ok(value) = <$ty>::decode_with_profile(data, limits, profile) {
                    for endian in [Endianness::Little, Endianness::Big] {
                        let bytes = value
                            .encode_with_profile(endian, limits, profile)
                            .expect("decoded NDR value must encode");
                        let decoded =
                            <$ty>::decode_with_profile(&bytes, limits, profile).expect("encoded NDR value must decode");
                        assert_eq!(
                            value, decoded,
                            "NDR round-trip must preserve typed protocol values"
                        );
                    }
                }
            }
        };
    }
    check!(KerberosRequest);
    check!(KerberosResponse);
    check!(NtlmRequest);
    check!(NtlmResponse);
}

/// Round-trip oracle for `ironrdp-egfx` PDU types: `decode` → `encode_vec` → re-`decode`.
///
/// Same shape and property as [`pdu_round_trip`] but scoped to `ironrdp-egfx`'s
/// own encoder surface. This is the egfx-scoped sibling of the `pdu_round_trip`
/// oracle and the first target under the egfx fuzz-coverage umbrella tracked at
/// the egfx-fuzz issue.
///
/// Coverage:
///
/// - `GfxPdu` is the top-level egfx command dispatch and transitively covers
///   `WireToSurface1Pdu`, `WireToSurface2Pdu`, `SolidFillPdu`,
///   `SurfaceToSurfacePdu`, `SurfaceToCachePdu`, `CacheToSurfacePdu`,
///   `EvictCacheEntryPdu`, `CreateSurfacePdu`, `DeleteSurfacePdu`,
///   `StartFramePdu`, `EndFramePdu`, `ResetGraphicsPdu`,
///   `MapSurfaceToOutputPdu`, `MapSurfaceToWindowPdu`,
///   `MapSurfaceToScaledOutputPdu`, `MapSurfaceToScaledWindowPdu`,
///   `FrameAcknowledgePdu`, `QoeFrameAcknowledgePdu`,
///   `DeleteEncodingContextPdu`, `CacheImportOfferPdu`, `CacheImportReplyPdu`.
/// - `CapabilitiesAdvertisePdu` and `CapabilitiesConfirmPdu` exercise the
///   capability-negotiation encoder surface (with `RawCapabilitySet` payloads
///   post-#1305's wire/typed split).
/// - `Avc420BitmapStream` and `Avc444BitmapStream` exercise the H.264 wire
///   container encoder.
///
/// What this catches: same as `pdu_round_trip` — `unreachable!()` reached on
/// decoder-accepted inputs, integer overflow / OOB in egfx encoders, panics
/// in the decoder when fed encoder-produced bytes.
///
/// What this does NOT catch: the OpenH264 input-construction wrapper,
/// multi-frame H.264 state. Those are sibling targets in the egfx
/// fuzz-coverage umbrella. ZGFX decompression is covered by
/// [`egfx_zgfx_decompress`].
pub fn egfx_round_trip(data: &[u8]) {
    use ironrdp_egfx::pdu::{
        Avc420BitmapStream, Avc444BitmapStream, CapabilitiesAdvertisePdu, CapabilitiesConfirmPdu, GfxPdu,
    };

    pdu_round_trip_one!(data, GfxPdu);
    pdu_round_trip_one!(data, CapabilitiesAdvertisePdu);
    pdu_round_trip_one!(data, CapabilitiesConfirmPdu);
    pdu_round_trip_one!(data, Avc420BitmapStream<'_>);
    pdu_round_trip_one!(data, Avc444BitmapStream<'_>);
}

/// AVC420 decode-side wrapper fuzz oracle.
///
/// Fuzzes the IronRDP wrapper layer between a wire `Avc420BitmapStream` and
/// the consumer's `H264Decoder`: `is_avc_format`, which decides whether the
/// input is length-prefixed, and `avc_to_annex_b`, the conversion that
/// `OpenH264Decoder` runs on length-prefixed input before OpenH264 sees it
/// (Annex B input is passed through unchanged).
///
/// The oracle runs two paths on each input:
///
/// - Direct: run `is_avc_format` and `avc_to_annex_b` on the raw fuzz input,
///   the conversion unconditionally so malformed length prefixes reach it.
///   This exercises the wrapper on arbitrary byte distributions, including
///   inputs that do not parse as `Avc420BitmapStream`.
/// - Decode-chain: try `Avc420BitmapStream::decode(data)`; on success, make
///   the same dispatch as `OpenH264Decoder::decode` on the stream's payload.
///   This exercises the wrapper on the realistic post-decode payload
///   distribution.
///
/// What this catches: panics in the wrapper, OOM via attacker-controlled
/// NAL length encoding, contract violations on the produced Annex-B byte
/// stream that downstream H264Decoder callers rely on.
///
/// What this does NOT catch: OpenH264 itself (covered by OSS-Fuzz), the
/// post-OpenH264 YUV-to-RGBA conversion path in `OpenH264Decoder::decode`,
/// AVC444 luma plus chroma split (covered by a sibling target).
pub fn egfx_avc420_decode(data: &[u8]) {
    use ironrdp_egfx::pdu::{Avc420BitmapStream, avc_to_annex_b, is_avc_format};

    let _ = is_avc_format(data);
    let _ = avc_to_annex_b(data);

    let mut cursor = ironrdp_core::ReadCursor::new(data);
    if let Ok(stream) = ironrdp_core::decode_cursor::<Avc420BitmapStream<'_>>(&mut cursor) {
        if is_avc_format(stream.data) {
            let _ = avc_to_annex_b(stream.data);
        }
    }
}

/// Reads arbitrary bytes as the `avc1` format block of a TSMF media type, as the `avcC` or `hvcC` record of a
/// multimedia redirection video configuration, and as a length-prefixed sample, as the players do with server data
/// before decoding it.
pub fn rdpev_h264(data: &[u8]) {
    use ironrdp_rdpev::h264::{parse_avcc, parse_hvcc, parse_mpeg2_video_info, to_annex_b};

    if let Some(config) = parse_mpeg2_video_info(data) {
        assert!(matches!(config.nal_length_size, 1 | 2 | 4));
    }
    if let Some(config) = parse_avcc(data) {
        assert!(matches!(config.nal_length_size, 1 | 2 | 4));
    }
    if let Some(config) = parse_hvcc(data) {
        assert!(matches!(config.nal_length_size, 1 | 2 | 4));
        // Each unit trades its 2-byte length for a 4-byte start code, so the units take at most twice the record.
        assert!(config.parameter_sets.len() <= 2 * data.len());
    }
    for nal_length_size in [1, 2, 4] {
        let mut out = Vec::new();
        if to_annex_b(data, nal_length_size, &mut out) && nal_length_size == 4 {
            // A 4-byte length becomes a 4-byte start code.
            assert_eq!(out.len(), data.len());
        }
    }
}

/// Reads arbitrary bytes as H.264 Annex B access units and NAL units, as the web client's
/// WebCodecs backend does with server data before configuring a decoder.
pub fn egfx_annex_b(data: &[u8]) {
    use ironrdp_egfx::annex_b::{AccessUnit, NalUnits, ParameterSets, SequenceParameterSet};

    for unit in NalUnits::new(data) {
        let _ = SequenceParameterSet::parse(unit);
    }
    let _ = SequenceParameterSet::parse(data);
    let mut sets = ParameterSets::default();
    let unit = AccessUnit::parse(data);
    sets.update(&unit);
    if let Some(key) = sets.key_access_unit(&unit) {
        assert!(0 < key.sps.width && 0 < key.sps.height);
        assert!(data.len() <= key.data.len());
    }
}

/// Multi-frame oracle for the EGFX graphics pipeline client.
///
/// H.264 decoding maintains reference-picture state, SPS/PPS context, and
/// decoder configuration across frames; surface caching and codec dispatch
/// state in egfx all carry forward across PDUs. Single-shot fuzzers cannot
/// reach frame-to-frame state corruption because they construct a fresh
/// decoder per iteration. This oracle constructs ONE `GraphicsPipelineClient`
/// at iteration start and drives a sequence of `GfxPdu`s through it, exposing
/// cross-PDU state to the fuzzer.
///
/// Harness shape: `Arbitrary`-derived `Vec<GfxPdu>` (each variant `Arbitrary`
/// via the cascade in PR #1334). Each PDU is encoded back to wire bytes,
/// wrapped in a single uncompressed ZGFX segment, and fed to the client's
/// public `DvcProcessor::process` entry point. This exercises the same path
/// production traffic takes: ZGFX decompress -> `GfxPdu` decode -> dispatch
/// to per-variant handler -> state machine + surface cache update.
///
/// What this catches: panics or sanitizer reports along the dispatch + state
/// machine path when fed adversarially-ordered or malformed-payload PDUs;
/// inconsistent surface-cache state under attacker-controlled
/// CreateSurface / DeleteSurface / Map* orderings; corrupted frame-id state
/// from interleaved StartFrame / EndFrame / FrameAcknowledge sequences;
/// ZGFX-wrapper integration bugs separate from the standalone ZGFX coverage
/// in `egfx_zgfx_decompress`.
///
/// What this does NOT catch: cross-frame H.264 decoder state corruption.
/// The client is constructed with `h264_decoder: None`, so H264-bearing
/// PDUs (WireToSurface1 with AVC codecs) don't reach the H.264 decoder.
/// The standalone `egfx_avc420_decode` and `egfx_avc444_decode` targets
/// cover the H.264 wrapper. Wiring a real (or mock) H.264 decoder into
/// this harness can be a follow-up if frame-to-frame H.264 state coverage
/// surfaces as a gap.
pub fn egfx_multi_frame(data: &[u8]) {
    use arbitrary::{Arbitrary as _, Unstructured};
    use ironrdp_core::encode_vec;
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::pdu::GfxPdu;
    use ironrdp_graphics::zgfx::wrap_uncompressed;

    /// No-op handler. Every callback default-impls in the trait, so the empty
    /// struct gets all defaults for free. The handler exists to satisfy
    /// `GraphicsPipelineClient::new`'s API; the fuzz oracle does not inspect
    /// any of the dispatched events.
    struct NoOpHandler;
    impl GraphicsPipelineHandler for NoOpHandler {}

    let mut unstructured = Unstructured::new(data);
    let Ok(pdus) = Vec::<GfxPdu>::arbitrary(&mut unstructured) else {
        return;
    };

    let mut client = GraphicsPipelineClient::new(Box::new(NoOpHandler), None);

    // Initialise the channel state by invoking the DvcProcessor::start entry.
    // The returned advertise message is discarded; the call's side effect is
    // putting the client's internal state machine into its post-start state.
    const FUZZ_CHANNEL_ID: u32 = 0;
    let _ = client.start(FUZZ_CHANNEL_ID);

    for pdu in pdus {
        // Encode each PDU back to wire bytes so the client processes through
        // the same decode + dispatch path real traffic takes. Skip PDUs whose
        // encoder rejects the Arbitrary-generated values rather than aborting
        // the iteration; the next PDU may still exercise interesting state.
        let Ok(pdu_bytes) = encode_vec(&pdu) else {
            continue;
        };

        // Wrap the encoded PDU in an uncompressed ZGFX segment so the client's
        // ZGFX decompressor produces the PDU bytes unmodified. This bypasses
        // the ZGFX decoder layer (covered separately by egfx_zgfx_decompress)
        // and concentrates fuzz pressure on the dispatch + state machine.
        let payload = wrap_uncompressed(&pdu_bytes);

        // Errors and panics propagate to libFuzzer naturally; we discard the
        // Result since the oracle's job is to surface bugs, not to enforce
        // dispatcher semantics.
        let _ = client.process(FUZZ_CHANNEL_ID, &payload);
    }
}

pub fn rle_decompress_bitmap(input: BitmapInput<'_>) {
    let mut out = Vec::new();

    let _ = ironrdp_graphics::rle::decompress_24_bpp(input.src, &mut out, input.width.into(), input.height.into());
    let _ = ironrdp_graphics::rle::decompress_16_bpp(input.src, &mut out, input.width.into(), input.height.into());
    let _ = ironrdp_graphics::rle::decompress_15_bpp(input.src, &mut out, input.width.into(), input.height.into());
    let _ = ironrdp_graphics::rle::decompress_8_bpp(input.src, &mut out, input.width.into(), input.height.into());
}

pub fn rdp6_encode_bitmap_stream(input: &BitmapInput<'_>) {
    use ironrdp_graphics::rdp6::{BitmapStreamEncoder, RgbAChannels, RgbChannels};

    let mut out = vec![0; input.src.len() * 2];

    let _ = BitmapStreamEncoder::new(input.width.into(), input.height.into()).encode_bitmap::<RgbChannels>(
        input.src,
        out.as_mut_slice(),
        false,
    );

    let _ = BitmapStreamEncoder::new(input.width.into(), input.height.into()).encode_bitmap::<RgbAChannels>(
        input.src,
        out.as_mut_slice(),
        true,
    );
}

pub fn rdp6_decode_bitmap_stream_to_rgb24(input: &BitmapInput<'_>) {
    use ironrdp_graphics::rdp6::BitmapStreamDecoder;

    let mut out = Vec::new();

    let _ = BitmapStreamDecoder::default().decode_bitmap_stream_to_rgb24(
        input.src,
        &mut out,
        usize::from(input.width),
        usize::from(input.height),
    );
}

pub fn cliprdr_format(input: &[u8]) {
    use ironrdp_cliprdr_format::bitmap::{dib_to_png, dibv5_to_png, png_to_cf_dib, png_to_cf_dibv5};
    use ironrdp_cliprdr_format::html::{cf_html_to_plain_html, plain_html_to_cf_html};

    let _ = png_to_cf_dib(input);
    let _ = png_to_cf_dibv5(input);

    let _ = dib_to_png(input);
    let _ = dibv5_to_png(input);

    let _ = cf_html_to_plain_html(input);

    if let Ok(input) = core::str::from_utf8(input) {
        let _ = plain_html_to_cf_html(input);
    }
}

pub fn channel_process(input: &[u8]) {
    use ironrdp_svc::SvcProcessor as _;

    // A printer with a cache store lets printer cache-data PDUs reach the store; an add event
    // for its `PRN1` port matches without knowing the printer name.
    let mut rdpdr = ironrdp_rdpdr::Rdpdr::new(Box::new(ironrdp_rdpdr::NoopRdpdrBackend), "Backend".to_owned())
        .with_smartcard(1)
        .with_drives(None)
        .with_printer_cache_store(std::sync::Arc::new(ironrdp_rdpdr::InMemoryRdpdrPrinterCacheStore::new()))
        .with_redirected_printer(ironrdp_rdpdr::RdpdrPrinter::new(
            2,
            "Printer".to_owned(),
            "Driver".to_owned(),
        ));

    let _ = rdpdr.process(input);
    dvc_server_process(input);
}

fn dvc_server_process(input: &[u8]) {
    use ironrdp_core::{encode_vec, impl_as_any};
    use ironrdp_dvc::pdu::{CapabilitiesResponsePdu, CapsVersion, CreateResponsePdu, CreationStatus, DrdynvcClientPdu};
    use ironrdp_dvc::{DrdynvcServer, DvcMessage, DvcProcessor, DvcServerProcessor};
    use ironrdp_pdu::PduResult;
    use ironrdp_svc::SvcProcessor as _;

    let mut server = DrdynvcServer::new().with_dynamic_channel(NoopServerDvc);
    let _ = server.start();
    if let Ok(caps) = encode_vec(&DrdynvcClientPdu::Capabilities(CapabilitiesResponsePdu::new(
        CapsVersion::V3,
    ))) {
        let _ = server.process(&caps);
    }
    if let Ok(open) = encode_vec(&DrdynvcClientPdu::Create(CreateResponsePdu::new(0, CreationStatus::OK))) {
        let _ = server.process(&open);
    }
    if server.create_channel(NoopServerDvc).is_ok() {
        let _ = server.close_channel(1);
    }
    if server.create_channel(NoopServerDvc).is_ok()
        && let Ok(decline) = encode_vec(&DrdynvcClientPdu::Create(CreateResponsePdu::new(
            2,
            CreationStatus::NO_LISTENER,
        )))
    {
        let _ = server.process(&decline);
        let _ = server.close_channel(2);
    }
    let _ = server.create_channel(NoopServerDvc);
    let _ = server.process(input);
    return;

    struct NoopServerDvc;

    impl_as_any!(NoopServerDvc);

    impl DvcProcessor for NoopServerDvc {
        fn channel_name(&self) -> &str {
            "fuzz"
        }

        fn max_message_size(&self) -> Option<usize> {
            Some(4096)
        }

        fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
            Ok(Vec::new())
        }

        fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
            Ok(Vec::new())
        }
    }

    impl DvcServerProcessor for NoopServerDvc {}
}

/// Drives the Azure Virtual Desktop multimedia redirection processor, whose framing and message decoding parse what
/// the server sends, with the writes `input` carries.
///
/// The input is a sequence of writes, each a 16-bit little-endian length then that many bytes, so messages split
/// across writes reach the framing decoder.
/// The handler accepts every renderer and answers each frame with a request, so the replies are encoded too.
/// It checks that the processor keeps no more renderers than its limits allow, and releases only renderers it kept.
pub fn mmr_channel_process(input: &[u8]) {
    use std::collections::BTreeSet;

    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_mmr::client::{
        ClientRequest, MAX_RENDERERS_PER_SOURCE, MAX_SOURCES, MmrClient, MmrHandler, Outbox, RendererId, StreamKind,
    };
    use ironrdp_mmr::msg::{Capabilities, SinkInitParams};
    use ironrdp_mmr::remoting::{AudioDecoderConfig, MediaFrame, VideoDecoderConfig};
    use ironrdp_mmr::webrtc::WebRtcControl;

    const CHANNEL_ID: u32 = 1;

    /// Accepts every renderer and asks for more after each frame, keeping the renderers the processor did not release.
    struct AcceptingHandler(BTreeSet<RendererId>);

    impl MmrHandler for AcceptingHandler {
        fn sink_init(&mut self, _host_version: Option<i64>, _params: Option<&SinkInitParams>) -> Capabilities {
            Capabilities::default()
        }

        fn renderer_created(&mut self, renderer: RendererId) {
            self.0.insert(renderer);
            assert!(self.0.len() <= MAX_SOURCES * MAX_RENDERERS_PER_SOURCE);
        }

        fn renderer_released(&mut self, renderer: RendererId) {
            assert!(self.0.remove(&renderer));
        }

        fn channel_closed(&mut self) {
            self.0.clear();
        }

        fn initialize_renderer(
            &mut self,
            _renderer: RendererId,
            _audio: Option<&AudioDecoderConfig>,
            _video: Option<&VideoDecoderConfig>,
            _out: &mut Outbox,
        ) -> bool {
            true
        }

        fn media_frame(&mut self, renderer: RendererId, stream: StreamKind, _frame: MediaFrame, out: &mut Outbox) {
            out.push(ClientRequest::ReadUntil {
                renderer,
                stream,
                count: 1,
            });
        }

        fn webrtc(&mut self, object_id: Option<u32>, control: WebRtcControl, out: &mut Outbox) {
            if let Some(object_id) = object_id {
                out.push(ClientRequest::WebRtc { object_id, control });
            }
        }
    }

    let mut client = MmrClient::new(Box::new(AcceptingHandler(BTreeSet::new())));
    let _ = client.start(CHANNEL_ID);
    let mut rest = input;
    while let [low, high, tail @ ..] = rest {
        let len = usize::from(u16::from_le_bytes([*low, *high])).min(tail.len());
        let (write, after) = tail.split_at(len);
        let _ = client.process(CHANNEL_ID, write);
        rest = after;
    }
    client.close(CHANNEL_ID);
}

/// Drives the multimedia redirection media handler of `ironrdp-rdpev-native` through the channel processor, with the
/// server messages and player polls `input` describes, and checks the handler's bookkeeping after each.
///
/// The input is a sequence of 13-byte records: an operation, an auxiliary byte, a source id, a 16-bit little-endian
/// renderer, demuxer or stream handle, and a 64-bit little-endian value.
/// The operation byte is taken modulo 18: operations 0 to 14 send a server message, 15 polls the player, and 16
/// closes and reopens the channel.
/// The operation byte divided by 18 picks, by its parity, one of two openings of the channel, whose handlers come from
/// one `MmrHandlers` as the client's do.
/// Operation 17 repeats the next record up to 1021 times, adding the repetition's index to its source, handle and
/// value, so that one record reaches the processor's and the handler's limits.
/// A flush (operation 7) leaves out its audio count when the auxiliary byte has bit 0 set, and its video count when it
/// has bit 1 set.
/// Each handler plays on an engine that decodes inline, with a backend that takes H.264 video and Opus audio and
/// decodes each sample to a 2x2 picture or to PCM, and with a silent audio output, so that 16-bit PCM plays too.
/// After each operation it checks, for both openings, that:
/// - the handler knows exactly the renderers its processor keeps, and it and its engine play the same renderers among
///   them;
/// - the engine plays no stream the handler does not read frames for, and the handler counts each ended stream once;
/// - a renderer starts each initialization as a new one: with no stream ended, not started, at rate 1, its clock
///   stopped at 0, at full volume and not muted;
/// - the layer groups, and the renderer mappings, stay within `MAX_PLACEMENTS`;
/// - no renderer mapping is left for a renderer the processor released, and a mapping without a source the handler
///   took stays until the server removes it, or until the processor releases a renderer with its handle and keeps no
///   other one;
/// - the processor passes a flush, start, rate, volume or loop request only for a renderer whose latest
///   initialization succeeded, and the handler asks for nothing about a renderer its processor does not keep or whose
///   latest initialization did not succeed, nor about one from an `RPC_R_INITIALIZE` until that initialization
///   succeeds;
/// - the processor answers a flush only for a renderer whose latest initialization succeeded, and only when the flush
///   carries a count.
///
/// Once a channel closes, its handler keeps nothing.
#[cfg(feature = "rdpev-native")]
pub fn mmr_handler_process(input: &[u8]) {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::Instant;

    use ironrdp_core::encode_vec;
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_mmr::client::{ClientRequest, MmrClient, MmrHandler, Outbox, RendererId, StreamKind};
    use ironrdp_mmr::frame::FramePrefix;
    use ironrdp_mmr::msg::{
        Capabilities, Control, ControlPayload, ControlType, LayerGroupParameters, MessageType, MmrMessage,
        SinkInitParams,
    };
    use ironrdp_mmr::remoting::{
        AudioCodec as MmrAudioCodec, AudioDecoderConfig, DecoderBuffer, DemuxerStreamInitializeCallback,
        DemuxerStreamReadUntilCallback, MediaFrame, ReadUntilStatus, Rect, RendererFlushUntil, RendererInitialize,
        RpcMessage, RpcProc, RpcValue, Size, VideoCodec as MmrVideoCodec, VideoDecoderConfig,
    };
    use ironrdp_mmr::webrtc::WebRtcControl;
    use ironrdp_rdpev_native::engine::{
        AudioCodec, AudioFormat, AudioOutput, Decoded, Decoder, DecoderBackend, MediaEngine, Packet, PcmBlock,
        TrackFormat, TrackKind, VideoCodec, VideoFormat,
    };
    use ironrdp_rdpev_native::mmr::{__test, MAX_PLACEMENTS, MmrHandlers, MmrMediaHandler, MmrPlayer};
    use ironrdp_rdpev_native::picture::Picture;

    const RECORD_LEN: usize = 13;
    const OPERATIONS: u8 = 18;
    const REPEAT: u8 = 17;
    const CHANNELS: u8 = 2;

    /// Takes H.264 video and Opus audio.
    struct SolidBackend;

    impl DecoderBackend for SolidBackend {
        fn supports(&self, format: &TrackFormat) -> bool {
            matches!(
                format,
                TrackFormat::Video(VideoFormat {
                    codec: VideoCodec::H264,
                    ..
                }) | TrackFormat::Audio(AudioFormat {
                    codec: AudioCodec::Opus,
                    ..
                })
            )
        }

        fn create(&self, format: &TrackFormat) -> Option<Box<dyn Decoder>> {
            let decoder: Box<dyn Decoder> = Box::new(SolidDecoder(format.kind()?));
            self.supports(format).then_some(decoder)
        }
    }

    /// Decodes each sample to a 2x2 picture, or to two PCM samples, of its first byte.
    struct SolidDecoder(TrackKind);

    impl Decoder for SolidDecoder {
        fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>) {
            let byte = packet.data.first().copied().unwrap_or(0);
            out.push(match self.0 {
                TrackKind::Video => Decoded::Picture(Picture {
                    time: packet.time.unwrap_or(0),
                    width: 2,
                    height: 2,
                    rgba: vec![byte; 16],
                }),
                TrackKind::Audio => Decoded::Audio(PcmBlock {
                    time: packet.time,
                    sample_rate: 48_000,
                    channels: 1,
                    samples: vec![i16::from(byte); 2],
                }),
            });
        }

        fn flush(&mut self) {}
    }

    struct SilentOutput;

    impl AudioOutput for SilentOutput {
        fn play(&mut self, _block: &PcmBlock) {}

        fn set_volume(&mut self, _volume: f32) {}

        fn flush(&mut self) {}
    }

    /// What the processor told the handler.
    #[derive(Default)]
    struct Seen {
        /// The renderers the processor keeps.
        kept: BTreeSet<RendererId>,
        /// The renderers the processor keeps whose latest initialization succeeded.
        initialized: BTreeSet<RendererId>,
        /// Renderers the processor released, not mapped again since.
        released: BTreeSet<RendererId>,
        /// Renderers with a mapping the handler has to keep.
        mapped: BTreeSet<RendererId>,
        /// Handles of the mappings without a source the handler has to keep.
        unscoped: BTreeSet<i32>,
    }

    impl Seen {
        /// Whether the handler is to refuse a new mapping, which it does once it keeps `MAX_PLACEMENTS` of them.
        fn mappings_full(&self) -> bool {
            MAX_PLACEMENTS <= self.mapped.len() + self.unscoped.len()
        }

        fn check_requests(&self, requests: &[ClientRequest]) {
            for request in requests {
                let Some(renderer) = request.renderer() else {
                    continue;
                };
                // oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (RPC_R_INITIALIZE detaches the previous local renderer from its callbacks, and a renderer without a local renderer has nothing to report)
                assert!(
                    self.initialized.contains(&renderer),
                    "{request:?} names a renderer the processor does not keep, or one not initialized"
                );
            }
        }

        /// Checks that the processor passes a playback request only for a renderer whose latest initialization
        /// succeeded, as Windows App has no local renderer for the others.
        fn check_playback(&self, renderer: RendererId) {
            // oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (the renderer's message handler drops the five playback requests while the renderer has no local renderer)
            assert!(
                self.initialized.contains(&renderer),
                "a playback request for {renderer:?}, which is not initialized"
            );
        }

        fn check(&self, handler: &MmrMediaHandler) {
            let kept = __test::kept(handler);
            // oracle: mutant renderer kept by the handler after the processor released it; engine renderer left open after its release
            assert!(
                kept.acquired.iter().eq(self.kept.iter()),
                "the handler's renderers are not the processor's: {kept:?}"
            );
            assert!(kept.renderers.keys().eq(kept.engine.keys()), "{kept:?}");
            assert!(kept.renderers.len() <= MAX_PLACEMENTS);
            assert!(
                kept.renderers.keys().all(|renderer| self.kept.contains(renderer)),
                "{kept:?}"
            );
            for (renderer, streams) in &kept.engine {
                let playing = &kept.renderers[renderer];
                // oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (each RPC_R_INITIALIZE drops the renderer's demuxer streams and hands the new local renderer only the new ones)
                assert!(
                    streams.iter().all(|stream| playing.streams.contains(stream)),
                    "{renderer:?} plays a stream it reads no frames for: {kept:?}"
                );
                // oracle: mutant stream end counted twice
                assert_eq!(
                    playing.ended.iter().collect::<BTreeSet<_>>().len(),
                    playing.ended.len(),
                    "{renderer:?} counts a stream's end twice: {kept:?}"
                );
            }
            // oracle: mutant renderer mapping limit not enforced; layer group limit not enforced
            assert!(kept.layer_groups.len() <= MAX_PLACEMENTS);
            assert!(kept.mappings.len() + kept.unscoped_mappings.len() <= MAX_PLACEMENTS);
            // oracle: mutant mapping refused within the limit; mapping taken past the limit
            assert!(
                kept.mappings.iter().eq(self.mapped.iter()),
                "the mappings are not those of {:?}: {kept:?}",
                self.mapped
            );
            // oracle: mutant mapping kept after its renderer is released
            assert!(
                kept.mappings.iter().all(|renderer| !self.released.contains(renderer)),
                "a mapping outlived its released renderer: {kept:?}"
            );
            // oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Overlay (mapping creation does not look at the renderer's initialization)
            // oracle: mutant mapping without a source dropped while a renderer whose initialization failed has its handle; mapping without a source kept after the last renderer with its handle is released
            assert!(
                kept.unscoped_mappings.iter().eq(self.unscoped.iter()),
                "the mappings without a source are not those of {:?}: {kept:?}",
                self.unscoped
            );
        }
    }

    /// Hands every call to the media handler, and records what the processor told it.
    struct Recording {
        handler: MmrMediaHandler,
        seen: Arc<Mutex<Seen>>,
    }

    impl Recording {
        fn seen(&self) -> MutexGuard<'_, Seen> {
            self.seen.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl MmrHandler for Recording {
        fn sink_init(&mut self, host_version: Option<i64>, params: Option<&SinkInitParams>) -> Capabilities {
            self.handler.sink_init(host_version, params)
        }

        fn source_created(&mut self, source_id: u32) {
            self.handler.source_created(source_id);
        }

        fn renderer_mapping(&mut self, source_id: Option<u32>, renderer_id: u32, mapping_id: Option<i64>) {
            self.handler.renderer_mapping(source_id, renderer_id, mapping_id);
            let handle = i32::from_ne_bytes(renderer_id.to_ne_bytes());
            let mut seen = self.seen();
            // A new mapping past the limit is refused; one that replaces a kept mapping is not.
            match (source_id, mapping_id) {
                (Some(source_id), Some(_)) => {
                    let renderer = RendererId { source_id, handle };
                    seen.released.remove(&renderer);
                    if !seen.mappings_full() || seen.mapped.contains(&renderer) {
                        seen.mapped.insert(renderer);
                    }
                }
                (Some(source_id), None) => {
                    seen.mapped.remove(&RendererId { source_id, handle });
                }
                (None, Some(_)) => {
                    if !seen.mappings_full() || seen.unscoped.contains(&handle) {
                        seen.unscoped.insert(handle);
                    }
                }
                (None, None) => {
                    seen.unscoped.remove(&handle);
                }
            }
        }

        fn configure_layer_group(
            &mut self,
            source_id: Option<u32>,
            mapping_id: Option<i64>,
            params: &LayerGroupParameters,
        ) {
            self.handler.configure_layer_group(source_id, mapping_id, params);
        }

        fn destroy_layer_group(&mut self, mapping_id: Option<i64>) {
            self.handler.destroy_layer_group(mapping_id);
        }

        fn renderer_created(&mut self, renderer: RendererId) {
            {
                let mut seen = self.seen();
                seen.kept.insert(renderer);
                seen.initialized.remove(&renderer);
            }
            self.handler.renderer_created(renderer);
        }

        fn renderer_released(&mut self, renderer: RendererId) {
            {
                let mut seen = self.seen();
                assert!(seen.kept.remove(&renderer), "released {renderer:?}, which was not kept");
                seen.initialized.remove(&renderer);
                seen.released.insert(renderer);
                seen.mapped.remove(&renderer);
                if !seen.kept.iter().any(|kept| kept.handle == renderer.handle) {
                    seen.unscoped.remove(&renderer.handle);
                }
            }
            self.handler.renderer_released(renderer);
        }

        fn initialization_started(&mut self, renderer: RendererId) {
            self.seen().initialized.remove(&renderer);
            self.handler.initialization_started(renderer);
        }

        fn initialize_renderer(
            &mut self,
            renderer: RendererId,
            audio: Option<&AudioDecoderConfig>,
            video: Option<&VideoDecoderConfig>,
            out: &mut Outbox,
        ) -> bool {
            let ready = self.handler.initialize_renderer(renderer, audio, video, out);
            {
                let mut seen = self.seen();
                if ready {
                    seen.initialized.insert(renderer);
                } else {
                    seen.initialized.remove(&renderer);
                }
                seen.check_requests(out.requests());
            }
            if ready {
                let kept = __test::kept(&self.handler);
                #[expect(clippy::float_cmp, reason = "a new renderer's rate is exactly 1")]
                let new = kept.renderers.get(&renderer).is_some_and(|initialized| {
                    initialized.ended.is_empty()
                        && !initialized.started
                        && initialized.rate == 1.0
                        && initialized.clock == Some((0, false))
                        && initialized.volume == Some((1.0, false))
                });
                // oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (each RPC_R_INITIALIZE plays on a new local renderer, paused at time 0 with the default rate and volume, unmuted, which keeps nothing of the previous one's ended streams)
                assert!(new, "{renderer:?} is not a new renderer once initialized: {kept:?}");
            }
            ready
        }

        fn flush(&mut self, renderer: RendererId, audio_count: Option<u32>, video_count: Option<u32>) {
            self.seen().check_playback(renderer);
            self.handler.flush(renderer, audio_count, video_count);
        }

        fn start_playing_from(&mut self, renderer: RendererId, time_usec: Option<i64>, out: &mut Outbox) {
            self.seen().check_playback(renderer);
            self.handler.start_playing_from(renderer, time_usec, out);
            self.seen().check_requests(out.requests());
        }

        fn set_playback_rate(&mut self, renderer: RendererId, rate: f64, out: &mut Outbox) {
            self.seen().check_playback(renderer);
            self.handler.set_playback_rate(renderer, rate, out);
            self.seen().check_requests(out.requests());
        }

        fn set_volume(&mut self, renderer: RendererId, volume: f64) {
            self.seen().check_playback(renderer);
            self.handler.set_volume(renderer, volume);
        }

        fn set_loop(&mut self, renderer: RendererId, enabled: bool) {
            self.seen().check_playback(renderer);
            self.handler.set_loop(renderer, enabled);
        }

        fn media_frame(&mut self, renderer: RendererId, stream: StreamKind, frame: MediaFrame, out: &mut Outbox) {
            self.handler.media_frame(renderer, stream, frame, out);
            self.seen().check_requests(out.requests());
        }

        fn read_until_callback(
            &mut self,
            renderer: RendererId,
            stream: StreamKind,
            callback: &DemuxerStreamReadUntilCallback,
            out: &mut Outbox,
        ) {
            self.handler.read_until_callback(renderer, stream, callback, out);
            self.seen().check_requests(out.requests());
        }

        fn webrtc(&mut self, object_id: Option<u32>, control: WebRtcControl, out: &mut Outbox) {
            self.handler.webrtc(object_id, control, out);
        }

        fn channel_closed(&mut self) {
            *self.seen() = Seen::default();
            self.handler.channel_closed();
        }
    }

    /// An opening of the channel.
    struct Opening {
        client: MmrClient,
        handler: MmrMediaHandler,
        player: MmrPlayer,
        seen: Arc<Mutex<Seen>>,
    }

    let handlers = MmrHandlers::new(("IronRDP".to_owned(), "1.0".to_owned()), || {
        MediaEngine::new(Arc::new(SolidBackend))
            .with_audio(Arc::new(|| -> Box<dyn AudioOutput> { Box::new(SilentOutput) }))
            .with_inline_decoding()
    });
    let mut openings: Vec<_> = (1..=u32::from(CHANNELS))
        .map(|channel_id| {
            let (handler, player) = handlers.handler();
            let seen = Arc::new(Mutex::new(Seen::default()));
            let mut client = MmrClient::new(Box::new(Recording {
                handler: handler.clone(),
                seen: Arc::clone(&seen),
            }));
            let _ = client.start(channel_id);
            Opening {
                client,
                handler,
                player,
                seen,
            }
        })
        .collect();

    let mut records = input.chunks_exact(RECORD_LEN);
    while let Some(record) = records.next() {
        let (repetitions, record) = if record[0] % OPERATIONS == REPEAT {
            match records.next() {
                Some(repeated) => (u16::from(record[1]) * 4 + 1, repeated),
                None => break,
            }
        } else {
            (1, record)
        };
        let index = record[0] / OPERATIONS % CHANNELS;
        let channel_id = u32::from(index) + 1;
        for step in 0..repetitions {
            let Opening {
                client,
                handler,
                player,
                seen,
            } = &mut openings[usize::from(index)];
            let aux = record[1];
            let source = u32::from(record[2]) + u32::from(step);
            let handle = i32::from(u16::from_le_bytes([record[3], record[4]])) + i32::from(step);
            let value = i64::from_le_bytes(record[5..].try_into().expect("8 bytes")).wrapping_add(i64::from(step));
            let bytes = value.to_le_bytes();
            let renderer_rpc = |proc, value| MmrMessage::cast_rpc(source, RpcMessage::new(handle, proc, Some(value)));
            let message = match record[0] % OPERATIONS {
                0 => {
                    let mut control = Control::new(ControlType::SINK_INIT);
                    control.sink_init = Some(SinkInitParams {
                        stream_is_demuxer_handle: Some(aux & 1 != 0),
                        ..SinkInitParams::default()
                    });
                    Some(MmrMessage::control(control))
                }
                1 => Some(MmrMessage {
                    id: Some(source),
                    ..MmrMessage::control(Control::new(ControlType::SOURCE_INIT))
                }),
                2 => Some(renderer_rpc(RpcProc::ACQUIRE_RENDERER, RpcValue::Integer(handle))),
                3 => Some(renderer_rpc(
                    RpcProc::R_INITIALIZE,
                    RpcValue::RendererInitialize(RendererInitialize {
                        client_handle: Some(handle),
                        audio_demuxer_handle: (aux & 1 != 0).then_some(i32::from(bytes[0])),
                        video_demuxer_handle: (aux & 2 != 0).then_some(i32::from(bytes[1])),
                        callback_handle: Some(handle),
                    }),
                )),
                4 => Some(renderer_rpc(
                    RpcProc::DS_INITIALIZE_CALLBACK,
                    RpcValue::DemuxerStreamInitializeCallback(DemuxerStreamInitializeCallback {
                        stream_type: None,
                        audio_decoder_config: (aux & 1 != 0).then(|| audio_config(aux >> 2, bytes)),
                        video_decoder_config: (aux & 2 != 0).then(|| video_config(aux >> 2, bytes)),
                    }),
                )),
                5 => Some(renderer_rpc(
                    RpcProc::DS_READUNTIL_CALLBACK,
                    RpcValue::DemuxerStreamReadUntilCallback(DemuxerStreamReadUntilCallback {
                        status: Some(ReadUntilStatus(i32::from(aux & 3))),
                        count: Some(u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])),
                        audio_decoder_config: Some(audio_config(aux >> 2, bytes)),
                        video_decoder_config: Some(video_config(aux >> 2, bytes)),
                    }),
                )),
                6 => {
                    let buffer = DecoderBuffer {
                        timestamp_usec: Some(value),
                        duration_usec: Some(i64::from(aux >> 2) * 10_000),
                        is_key_frame: Some(aux & 1 != 0),
                        is_eos: Some(aux & 2 != 0),
                        ..DecoderBuffer::default()
                    };
                    encode_vec(&MediaFrame::new(buffer, vec![aux; 4]))
                        .ok()
                        .map(|frame| MmrMessage {
                            id: Some(source),
                            message_type: Some(MessageType::MSRDC_DATA),
                            stream: Some(u32::from(u16::from_le_bytes([record[3], record[4]])) + u32::from(step)),
                            data: Some(frame),
                            ..MmrMessage::default()
                        })
                }
                7 => Some(renderer_rpc(
                    RpcProc::R_FLUSHUNTIL,
                    RpcValue::RendererFlushUntil(RendererFlushUntil {
                        audio_count: (aux & 1 == 0)
                            .then(|| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
                        video_count: (aux & 2 == 0)
                            .then(|| u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])),
                        callback_handle: Some(handle),
                    }),
                )),
                8 => Some(renderer_rpc(RpcProc::R_STARTPLAYINGFROM, RpcValue::Integer64(value))),
                9 => Some(renderer_rpc(
                    RpcProc::R_SETPLAYBACKRATE,
                    RpcValue::Double(f64::from_le_bytes(bytes)),
                )),
                10 => Some(renderer_rpc(
                    RpcProc::R_SETVOLUME,
                    RpcValue::Double(f64::from_le_bytes(bytes)),
                )),
                11 => Some(renderer_rpc(RpcProc::R_SETLOOP, RpcValue::Boolean(aux & 1 != 0))),
                12 => {
                    let mut control = Control::new(ControlType::SET_RENDERER_MAPPING);
                    control.target = Some(i64::from(handle));
                    control.payload = (aux & 2 != 0).then_some(ControlPayload::Value(value));
                    Some(MmrMessage {
                        id: (aux & 1 != 0).then_some(source),
                        ..MmrMessage::control(control)
                    })
                }
                13 => {
                    let mut control = Control::new(ControlType::CONFIGURE_LAYER_GROUP);
                    control.target = (aux & 2 != 0).then_some(value);
                    control.payload = Some(ControlPayload::LayerGroup(LayerGroupParameters {
                        rect: Some(Rect {
                            x: Some(i32::from(i16::from_le_bytes([bytes[0], bytes[1]]))),
                            y: Some(i32::from(i16::from_le_bytes([bytes[2], bytes[3]]))),
                            width: Some(i32::from(i16::from_le_bytes([bytes[4], bytes[5]]))),
                            height: Some(i32::from(i16::from_le_bytes([bytes[6], bytes[7]]))),
                        }),
                        ..LayerGroupParameters::default()
                    }));
                    Some(MmrMessage {
                        id: (aux & 1 != 0).then_some(source),
                        ..MmrMessage::control(control)
                    })
                }
                14 => {
                    let mut control = Control::new(ControlType::DESTROY_LAYER_GROUP);
                    control.target = (aux & 1 != 0).then_some(value);
                    Some(MmrMessage::control(control))
                }
                15 => {
                    let poll = player.poll(Instant::now(), 64, 64);
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .check_requests(&poll.requests);
                    let _ = client.send(poll.requests);
                    None
                }
                16 => {
                    client.close(channel_id);
                    check_closed(handler);
                    let _ = client.start(channel_id);
                    None
                }
                // A repetition of a repetition repeats nothing.
                _ => None,
            };
            // Windows App answers a flush only with a local renderer, and only when the flush carries a count.
            // oracle: reference Windows App MsMmrDVCPlugin.dll 1.0.2610.26004 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams and §Playback (no answer without a local renderer; RPC_R_FLUSHUNTIL_CALLBACK only for a flush with a count)
            let flush_answered = (record[0] % OPERATIONS == 7).then(|| {
                let renderer = RendererId {
                    source_id: source,
                    handle,
                };
                let initialized = seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .initialized
                    .contains(&renderer);
                initialized && aux & 3 != 3
            });
            if let Some(Ok(encoded)) = message.map(|message| encode_vec(&message)) {
                let length = u32::try_from(encoded.len()).expect("a message of a few bytes");
                let mut write = encode_vec(&FramePrefix { length }).expect("a length prefix");
                write.extend_from_slice(&encoded);
                let answered = client
                    .process(channel_id, &write)
                    .is_ok_and(|written| !written.is_empty());
                if let Some(expected) = flush_answered {
                    assert_eq!(answered, expected, "the answer to a flush with auxiliary byte {aux}");
                }
            }
            for opening in &openings {
                opening
                    .seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .check(&opening.handler);
            }
        }
    }
    for (opening, channel_id) in openings.iter_mut().zip(1..) {
        opening.client.close(channel_id);
        check_closed(&opening.handler);
    }
    return;

    fn check_closed(handler: &MmrMediaHandler) {
        let kept = __test::kept(handler);
        // oracle: mutant handler mappings kept after its channel closes
        assert!(
            kept.acquired.is_empty()
                && kept.renderers.is_empty()
                && kept.engine.is_empty()
                && kept.layer_groups.is_empty()
                && kept.mappings.is_empty()
                && kept.unscoped_mappings.is_empty(),
            "{kept:?}"
        );
    }

    /// An audio configuration of `codec`, its other fields taken from `bytes`.
    fn audio_config(codec: u8, bytes: [u8; 8]) -> AudioDecoderConfig {
        AudioDecoderConfig {
            codec: Some(MmrAudioCodec(i32::from(codec))),
            sample_format: Some(i32::from(bytes[0] & 3)),
            channel_layout: Some(i32::from(bytes[1] & 15)),
            samples_per_second: Some(i32::from(u16::from_le_bytes([bytes[2], bytes[3]]))),
            extra_data: Some(bytes[4..].to_vec()),
            ..AudioDecoderConfig::default()
        }
    }

    /// A video configuration of `codec`, its other fields taken from `bytes`.
    fn video_config(codec: u8, bytes: [u8; 8]) -> VideoDecoderConfig {
        VideoDecoderConfig {
            codec: Some(MmrVideoCodec(i32::from(codec))),
            coded_size: Some(Size {
                width: Some(i32::from(bytes[0])),
                height: Some(i32::from(bytes[1])),
            }),
            natural_size: (bytes[2] & 1 != 0).then_some(Size {
                width: Some(i32::from(bytes[3])),
                height: Some(i32::from(bytes[4])),
            }),
            extra_data: Some(bytes[5..].to_vec()),
            ..VideoDecoderConfig::default()
        }
    }
}

/// Drives the Easy Print ([MS-RDPEXPS]) processors, whose interface and dialog bookkeeping parses what the server
/// sends, with the messages `input` carries.
///
/// The input is a sequence of messages, each a 16-bit little-endian length then that many bytes, so a run reaches
/// state one message cannot: an initialized printer, an open dialog, and the callback reporting it.
///
/// [MS-RDPEXPS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
pub fn rdpexps_channel_process(input: &[u8]) {
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_rdpexps::driver::{PrinterDriverClient, PrinterDriverHandler};
    use ironrdp_rdpexps::pdu::driver::DocumentPropertiesRequest;
    use ironrdp_rdpexps::ticket::{PrintTicketClient, PrintTicketHandler};

    const CHANNEL_ID: u32 = 1;

    /// Accepts the printer and opens every dialog, so the requests reach the dialog bookkeeping.
    struct AcceptingDriver;

    impl PrinterDriverHandler for AcceptingDriver {
        fn initialize_printer(&mut self, _client_printer_id: u32) -> u32 {
            0
        }

        fn start_document_properties(&mut self, _channel_id: u32, _request: DocumentPropertiesRequest) -> u32 {
            0
        }

        fn start_printer_properties(&mut self, _channel_id: u32, _flags: u32, _server_window: u64) -> u32 {
            0
        }
    }

    struct DefaultTicketHandler;

    impl PrintTicketHandler for DefaultTicketHandler {}

    let mut ticket = PrintTicketClient::new(Box::new(DefaultTicketHandler));
    let mut driver = PrinterDriverClient::new(Box::new(AcceptingDriver));
    let _ = ticket.start(CHANNEL_ID);
    let _ = driver.start(CHANNEL_ID);
    let mut rest = input;
    while let [low, high, tail @ ..] = rest {
        let len = usize::from(u16::from_le_bytes([*low, *high])).min(tail.len());
        let (message, after) = tail.split_at(len);
        let _ = ticket.process(CHANNEL_ID, message);
        let _ = driver.process(CHANNEL_ID, message);
        // Any dialog the message opened closes, and the server is told.
        let _ = driver.complete_printer_properties(1, 0);
        let _ = driver.complete_document_properties(1, 0, message.to_vec());
        rest = after;
    }
    ticket.close(CHANNEL_ID);
    driver.close(CHANNEL_ID);
}

pub fn cliprdr_channel_process(input: &[u8]) {
    use ironrdp_svc::SvcProcessor as _;

    let mut cliprdr = ironrdp_cliprdr::Cliprdr::<ironrdp_cliprdr::Client>::new(Box::new(NoopCliprdrFuzzBackend));
    let _ = cliprdr.process(input);
}

/// The URBDRC (MS-RDPEUSB / USB redirection) client→server PDUs a server
/// decodes off the wire. `UrbdrcClientControlPdu` is the main-channel family;
/// `UrbdrcClientDevicePdu<Raw>` is the per-device family, which carries the URB
/// completions, IO-control completions and interface-info results.
///
/// Decoding `UrbdrcClientDevicePdu<Raw>` only slurps each URB *result* body into
/// `Raw` — the operation-specific reinterpretation of those length-prefixed
/// payloads (`SELECT_CONFIGURATION` / `SELECT_INTERFACE` / interface-info / isoch
/// results, the historical home of unchecked-read panics) happens later in the
/// stateful server handlers via `into_expected`, so `<Raw>` alone never reaches
/// them. Those result decoders are all public, so we also drive them directly on
/// the raw input to keep the whole bounds-checked decode surface fuzzed.
pub fn rdpeusb_decode(data: &[u8]) {
    use ironrdp_core::{ReadCursor, decode};
    use ironrdp_rdpeusb::pdu::completion::ts_urb_result::{
        Raw, TsUrbGetCurrFrameNumResult, TsUrbIsochTransferResult, TsUrbSelectConfigResult, TsUrbSelectInterfaceResult,
        TsUsbdInterfaceInfoResult, TsUsbdPipeInfoResult,
    };
    use ironrdp_rdpeusb::pdu::{UrbdrcClientControlPdu, UrbdrcClientDevicePdu};

    // Top-level client→server PDU families, off the two DVC channels.
    let _ = decode::<UrbdrcClientControlPdu>(data);
    let _ = decode::<UrbdrcClientDevicePdu<Raw>>(data);

    // The length-prefixed URB / interface-info *result* payload decoders the
    // per-device family reinterprets `Raw` into once correlated with a request.
    let _ = TsUrbSelectConfigResult::decode(&mut ReadCursor::new(data));
    let _ = TsUrbSelectInterfaceResult::decode(&mut ReadCursor::new(data));
    let _ = TsUrbGetCurrFrameNumResult::decode(&mut ReadCursor::new(data));
    let _ = TsUrbIsochTransferResult::decode(&mut ReadCursor::new(data));
    let _ = decode::<TsUsbdInterfaceInfoResult>(data);
    let _ = decode::<TsUsbdPipeInfoResult>(data);
}

/// Minimal backend for fuzzing that enables file transfer capabilities
/// so the fuzzer can exercise lock, file list, and file contents paths.
#[derive(Debug)]
struct NoopCliprdrFuzzBackend;

ironrdp_core::impl_as_any!(NoopCliprdrFuzzBackend);

impl ironrdp_cliprdr::backend::CliprdrBackend for NoopCliprdrFuzzBackend {
    fn temporary_directory(&self) -> &str {
        "/tmp"
    }

    fn client_capabilities(&self) -> ironrdp_cliprdr::pdu::ClipboardGeneralCapabilityFlags {
        use ironrdp_cliprdr::pdu::ClipboardGeneralCapabilityFlags;
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {}
    fn on_request_format_list(&mut self) {}
    fn on_process_negotiated_capabilities(&mut self, _: ironrdp_cliprdr::pdu::ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, _: &[ironrdp_cliprdr::pdu::ClipboardFormat]) {}
    fn on_format_data_request(&mut self, _: ironrdp_cliprdr::pdu::FormatDataRequest) {}
    fn on_format_data_response(&mut self, _: ironrdp_cliprdr::pdu::FormatDataResponse<'_>) {}
    fn on_file_contents_request(&mut self, _: ironrdp_cliprdr::pdu::FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _: ironrdp_cliprdr::pdu::FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: ironrdp_cliprdr::pdu::LockDataId) {}
    fn on_unlock(&mut self, _: ironrdp_cliprdr::pdu::LockDataId) {}

    // Fixed clock so fuzz runs are reproducible regardless of wall-clock timing
    fn now_ms(&self) -> u64 {
        0
    }
}

// RDP-UDP transport oracles.
//
// The transport splits into three layers that fail in different ways, so the
// oracles are layered to match rather than pointing one decode target at all of
// it. From cheapest to most stateful:
//
//   1. `rdpeudp_pdu_decode` / `rdpemt_pdu_decode`: hostile bytes into every
//      wire structure. Crash-only, and the baseline the others build on.
//   2. `rdpeudp_pdu_round_trip` / `rdpemt_pdu_round_trip`: structure-aware.
//      These assert re-decode equality and, unlike the crash-only targets,
//      that `size()` agrees with what `encode` actually wrote. A size that
//      under-reports is how a decoder gets handed a truncated buffer.
//   3. `rdpeudp_prefix_transform`, `rdpeudp_ack_vector`,
//      `rdpeudp_connection`, `rdpemt_tunnel`: the pieces with state or
//      attacker-influenced allocation, where a crash-only oracle is blind.

/// Decodes hostile bytes as each RDP-UDP wire structure.
///
/// The first byte selects the structure so libFuzzer builds a per-structure
/// corpus rather than averaging one coverage signal across all of them.
pub fn rdpeudp_pdu_decode(data: &[u8]) {
    use ironrdp_core::decode;
    use ironrdp_rdpeudp::pdu::{
        AckOfAcksPayload, AckPayload, AckVectorPayload, CorrelationIdPayload, DataHeader, DelayAckInfoPayload,
        FecHeader, OverheadSizePayload, SynDataExPayload, SynDataPayload, V1AckOfAcksHeader, V1AckVectorHeader,
        V1Datagram, V2Header, V2Packet,
    };

    let Some((selector, payload)) = data.split_first() else {
        return;
    };

    match selector % 15 {
        0 => drop(decode::<V1Datagram>(payload)),
        1 => drop(decode::<FecHeader>(payload)),
        2 => drop(decode::<V1AckVectorHeader>(payload)),
        3 => drop(decode::<V1AckOfAcksHeader>(payload)),
        4 => drop(decode::<SynDataPayload>(payload)),
        5 => drop(decode::<SynDataExPayload>(payload)),
        6 => drop(decode::<CorrelationIdPayload>(payload)),
        7 => drop(decode::<V2Packet>(payload)),
        8 => drop(decode::<V2Header>(payload)),
        9 => drop(decode::<AckPayload>(payload)),
        10 => drop(decode::<AckVectorPayload>(payload)),
        11 => drop(decode::<AckOfAcksPayload>(payload)),
        12 => drop(decode::<DelayAckInfoPayload>(payload)),
        13 => drop(decode::<OverheadSizePayload>(payload)),
        _ => drop(decode::<DataHeader>(payload)),
    }
}

/// Decodes hostile bytes as each multitransport wire structure.
pub fn rdpemt_pdu_decode(data: &[u8]) {
    use ironrdp_core::decode;
    use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, MultitransportResponsePdu};
    use ironrdp_rdpemt::pdu::{
        TunnelCreateRequest, TunnelCreateResponse, TunnelData, TunnelHeader, TunnelPdu, TunnelSubHeader,
    };

    let Some((selector, payload)) = data.split_first() else {
        return;
    };

    match selector % 8 {
        0 => drop(decode::<TunnelPdu>(payload)),
        1 => drop(decode::<TunnelHeader>(payload)),
        2 => drop(decode::<TunnelSubHeader>(payload)),
        3 => drop(decode::<TunnelCreateRequest>(payload)),
        4 => drop(decode::<TunnelCreateResponse>(payload)),
        5 => drop(decode::<TunnelData>(payload)),
        6 => drop(decode::<MultitransportRequestPdu>(payload)),
        _ => drop(decode::<MultitransportResponsePdu>(payload)),
    }
}

/// Round-trips structure-aware RDP-UDP PDUs and checks `size()` against the
/// bytes `encode` actually wrote.
///
/// The size check is the part a decode-only oracle cannot reach. `encode_vec`
/// allocates from `size()`, so a `size()` that over-reports leaves trailing
/// zeros that re-decode happens to tolerate, and one that under-reports would
/// have panicked inside the cursor long before any decoder saw it.
pub fn rdpeudp_pdu_round_trip(data: &[u8]) {
    use arbitrary::{Arbitrary as _, Unstructured};
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_rdpeudp::pdu::{V1Datagram, V2Packet};

    fn check<T>(pdu: &T)
    where
        T: ironrdp_core::Encode + core::fmt::Debug + PartialEq + for<'a> ironrdp_core::Decode<'a>,
    {
        let Ok(encoded) = encode_vec(pdu) else {
            return;
        };

        assert_eq!(
            pdu.size(),
            encoded.len(),
            "size() disagrees with the encoded length for {pdu:?}"
        );

        // Re-decoding our own bytes must succeed, and re-encoding the result
        // must reproduce them exactly.
        //
        // The comparison is on bytes rather than values on purpose. The v1 and
        // v2 encoders derive the payload-gating flags from which `Option`
        // fields are populated, so an `Arbitrary` value that sets a flag
        // without the payload it gates is normalised on the way out. That is
        // the encoder behaving correctly. What must not happen is the wire
        // form changing on a second pass, which is what silent corruption
        // would look like from a peer.
        match decode::<T>(&encoded) {
            Ok(reparsed) => match encode_vec(&reparsed) {
                Ok(re_encoded) => assert_eq!(
                    encoded, re_encoded,
                    "re-encoding a decoded {pdu:?} produced different bytes"
                ),
                Err(e) => panic!("re-encoding a value we just decoded failed: {e}"),
            },
            Err(e) => panic!("re-decoding our own encoding failed: {e}"),
        }
    }

    let mut unstructured = Unstructured::new(data);
    let Ok(select_v2) = bool::arbitrary(&mut unstructured) else {
        return;
    };

    if select_v2 {
        if let Ok(packet) = V2Packet::arbitrary(&mut unstructured) {
            check(&packet);
        }
    } else if let Ok(datagram) = V1Datagram::arbitrary(&mut unstructured) {
        check(&datagram);
    }
}

/// Round-trips structure-aware multitransport PDUs with the same size check.
pub fn rdpemt_pdu_round_trip(data: &[u8]) {
    use arbitrary::{Arbitrary as _, Unstructured};
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_rdpemt::pdu::TunnelPdu;

    let mut unstructured = Unstructured::new(data);
    let Ok(pdu) = TunnelPdu::arbitrary(&mut unstructured) else {
        return;
    };

    // `TunnelPdu` decodes as a union but each variant owns its encoder, so the
    // size check happens per variant.
    let encoded = match &pdu {
        TunnelPdu::CreateRequest(inner) => encode_and_check(inner),
        TunnelPdu::CreateResponse(inner) => encode_and_check(inner),
        TunnelPdu::Data(inner) => encode_and_check(inner),
    };

    let Some(encoded) = encoded else {
        return;
    };

    match decode::<TunnelPdu>(&encoded) {
        Ok(reparsed) => {
            let re_encoded = match &reparsed {
                TunnelPdu::CreateRequest(inner) => encode_vec(inner),
                TunnelPdu::CreateResponse(inner) => encode_vec(inner),
                TunnelPdu::Data(inner) => encode_vec(inner),
            };
            match re_encoded {
                Ok(bytes) => assert_eq!(encoded, bytes, "re-encoding a decoded {pdu:?} produced different bytes"),
                Err(e) => panic!("re-encoding a value we just decoded failed: {e}"),
            }
        }
        Err(e) => panic!("re-decoding our own encoding failed: {e}"),
    }
}

/// Encodes a PDU and asserts `size()` matches what was written.
fn encode_and_check<T: ironrdp_core::Encode + core::fmt::Debug>(pdu: &T) -> Option<Vec<u8>> {
    let encoded = ironrdp_core::encode_vec(pdu).ok()?;
    assert_eq!(
        pdu.size(),
        encoded.len(),
        "size() disagrees with the encoded length for {pdu:?}"
    );
    Some(encoded)
}

/// Exercises the RDP-UDP2 packet-prefix transform.
///
/// The transform prepends a prefix byte and then swaps it with byte 7, in
/// place, padding short packets first. It is the one place in the transport
/// that mutates a caller's buffer, it runs on every datagram in both
/// directions, and its edge cases are all at lengths near the swap offset.
/// Feeding it arbitrary lengths is the cheapest way to find an index that
/// escapes the buffer.
pub fn rdpeudp_prefix_transform(data: &[u8]) {
    use ironrdp_rdpeudp::pdu::{decode_with_prefix, encode_with_prefix};

    // Receive direction: hostile bytes straight off the wire.
    let mut wire = data.to_vec();
    let _ = decode_with_prefix(&mut wire);

    // Send direction, then back again. Whatever the encoder produces the
    // decoder must accept, and must hand back the bytes that went in.
    let mut encoded = Vec::new();
    if let Ok(written) = encode_with_prefix(data, false, &mut encoded) {
        let mut round_trip = encoded[..written].to_vec();
        match decode_with_prefix(&mut round_trip) {
            Ok((_prefix, body)) => {
                if data.is_empty() {
                    // The prefix byte carries Short_Packet_Length, and 3.1.1.1.5.2
                    // reads zero as "not a short packet" rather than as a length.
                    // An empty packet is therefore the one input the transform
                    // cannot round-trip: it comes back as the seven padding bytes.
                    // RDP-UDP2 never emits one, because the v2 header alone is two
                    // bytes, so this is a property of the encoding rather than a
                    // defect. It is asserted so that a change which makes empty
                    // packets representable does not pass unnoticed.
                    assert_eq!(body, &[0u8; 7], "empty packet did not decode as padding");
                } else {
                    assert_eq!(
                        body,
                        data,
                        "prefix transform did not round-trip a {}-byte packet",
                        data.len()
                    );
                }
            }
            Err(e) => panic!("decoder rejected our own prefix encoding: {e}"),
        }
    }
}

/// Drives the RDP-UDP connection state machine through an arbitrary sequence
/// of wire events and clock advances.
///
/// This is the oracle a decode target cannot stand in for. The transport keeps
/// send and receive windows, a retransmission timer, congestion state and a
/// handshake state machine, and the interesting failures are orderings rather
/// than single malformed datagrams: an ACK for a sequence never sent, a
/// retransmit timer firing after close, a window that advances past its own
/// base. Each step feeds one datagram or moves the clock, and the loop asserts
/// the invariants that must survive whatever order the fuzzer picks.
pub fn rdpeudp_connection(data: &[u8]) {
    use arbitrary::{Arbitrary as _, Unstructured};
    use ironrdp_core::encode_vec;
    use ironrdp_rdpeudp::pdu::{V1Datagram, V2Packet};
    use ironrdp_rdpeudp::{ConnectionConfig, MonotonicInstant, RdpeudpConnection};

    #[derive(Debug, arbitrary::Arbitrary)]
    enum Step {
        /// Feed a structurally valid v1 datagram.
        HandleV1(V1Datagram),
        /// Feed a structurally valid v2 packet.
        HandleV2(V2Packet),
        /// Feed raw bytes, which is what a hostile peer actually sends.
        HandleRaw(Vec<u8>),
        /// Move the clock forward and let timers fire.
        Advance(u16),
        /// Queue application data.
        Send(Vec<u8>),
        /// Close locally.
        Close,
    }

    let mut unstructured = Unstructured::new(data);
    let Ok(steps) = Vec::<Step>::arbitrary(&mut unstructured) else {
        return;
    };

    let config = ConnectionConfig {
        // A version 3 SYN carries this, so `connect` requires it. The value
        // is arbitrary here: the fuzzer drives the peer side, not the
        // multitransport request the hash would really come from.
        cookie_hash: Some([0u8; 32]),
        ..ConnectionConfig::default()
    };
    let mut now = MonotonicInstant::from_millis(0);
    let Ok(mut conn) = RdpeudpConnection::connect(config, now) else {
        return;
    };

    let mut was_closed = false;

    for step in steps {
        let mut advanced = false;

        match step {
            Step::HandleV1(datagram) => {
                if let Ok(mut bytes) = encode_vec(&datagram) {
                    let _ = conn.handle_datagram(&mut bytes, now);
                }
            }
            Step::HandleV2(packet) => {
                if let Ok(mut bytes) = encode_vec(&packet) {
                    let _ = conn.handle_datagram(&mut bytes, now);
                }
            }
            Step::HandleRaw(mut bytes) => {
                let _ = conn.handle_datagram(&mut bytes, now);
            }
            Step::Advance(millis) => {
                now = now + core::time::Duration::from_millis(u64::from(millis));
                conn.handle_timeout(now);
                advanced = true;
            }
            Step::Send(payload) => {
                let _ = conn.send(payload);
            }
            Step::Close => conn.close(),
        }

        // Close is terminal. A connection that reopens itself would let a peer
        // resurrect a session the application already tore down.
        if was_closed {
            assert!(conn.is_closed(), "a closed connection became open again");
            assert!(!conn.is_established(), "a closed connection reported established");
        }
        was_closed |= conn.is_closed();

        // Draining must terminate. A generator that yields forever is a hang,
        // which libFuzzer reports only as a timeout with no useful stack, so
        // bound it here and fail loudly instead.
        let mut transmits = 0u32;
        while conn.poll_transmit(now).is_some() {
            transmits += 1;
            assert!(transmits < 10_000, "poll_transmit did not drain");
        }

        let mut events = 0u32;
        while conn.poll_event().is_some() {
            events += 1;
            assert!(events < 10_000, "poll_event did not drain");
        }

        // `handle_timeout` must retire or re-arm every timer it fired. If one
        // is still due at the same instant afterwards, the driver's
        // `sleep_until` returns immediately, calls `handle_timeout` again, and
        // the loop spins at full CPU for as long as the connection lives. The
        // check is only meaningful right after a clock advance, because
        // between advances a timer legitimately stays due until the driver
        // gets to it.
        if advanced {
            if let Some(deadline) = conn.poll_timeout() {
                assert!(
                    deadline > now,
                    "handle_timeout left a timer due at {deadline:?} with now={now:?}, which spins the driver"
                );
            }
        }
    }
}

/// Drives the multitransport tunnel state machine from both sides.
///
/// The tunnel validates a request ID and a security cookie before it will
/// carry data, so the failure this targets is a sequence that reaches the
/// established state without presenting the right cookie.
pub fn rdpemt_tunnel(data: &[u8]) {
    use arbitrary::{Arbitrary as _, Unstructured};
    use ironrdp_core::encode_vec;
    use ironrdp_rdpemt::pdu::{SECURITY_COOKIE_LEN, TunnelPdu};
    use ironrdp_rdpemt::{RdpemtTunnel, Side, TunnelConfig};

    #[derive(Debug, arbitrary::Arbitrary)]
    enum Step {
        HandlePdu(TunnelPdu),
        HandleRaw(Vec<u8>),
        SendData(Vec<u8>),
    }

    #[derive(Debug, arbitrary::Arbitrary)]
    struct Session {
        server_side: bool,
        request_id: u32,
        security_cookie: [u8; SECURITY_COOKIE_LEN],
        steps: Vec<Step>,
    }

    let mut unstructured = Unstructured::new(data);
    let Ok(session) = Session::arbitrary(&mut unstructured) else {
        return;
    };

    let config = TunnelConfig {
        request_id: session.request_id,
        security_cookie: session.security_cookie,
    };
    let mut tunnel = if session.server_side {
        RdpemtTunnel::server(config)
    } else {
        RdpemtTunnel::client(config)
    };

    let expected_side = if session.server_side {
        Side::Server
    } else {
        Side::Client
    };

    for step in session.steps {
        match step {
            Step::HandlePdu(pdu) => {
                // Encode through the owning variant: `TunnelPdu` decodes as a
                // union but does not itself implement `Encode`.
                let bytes = match &pdu {
                    TunnelPdu::CreateRequest(inner) => encode_vec(inner),
                    TunnelPdu::CreateResponse(inner) => encode_vec(inner),
                    TunnelPdu::Data(inner) => encode_vec(inner),
                };
                if let Ok(bytes) = bytes {
                    let _ = tunnel.handle_pdu(&bytes);
                }
            }
            Step::HandleRaw(bytes) => {
                let _ = tunnel.handle_pdu(&bytes);
            }
            Step::SendData(payload) => {
                let _ = tunnel.send_data(&payload);
            }
        }

        // A tunnel never changes which end of the connection it is.
        assert_eq!(tunnel.side(), expected_side, "tunnel changed sides");

        // Established and failed are mutually exclusive; a tunnel that is both
        // would carry data over a handshake that was rejected.
        assert!(
            !(tunnel.is_established() && tunnel.is_failed()),
            "tunnel reported established and failed at once"
        );

        let mut pdus = 0u32;
        while tunnel.poll_pdu().is_some() {
            pdus += 1;
            assert!(pdus < 10_000, "poll_pdu did not drain");
        }

        let mut events = 0u32;
        while tunnel.poll_event().is_some() {
            events += 1;
            assert!(events < 10_000, "poll_event did not drain");
        }
    }
}

/// Bounds the allocation an ACK vector can induce.
///
/// `V1AckVectorHeader` and `AckVectorPayload` are governed by different specs
/// with different caps. [MS-RDPEUDP] 2.2.2.7 caps the v1 header at 2048
/// elements, run-length coded, so a short datagram can describe a very long
/// run. [MS-RDPEUDP2] 2.2.1.2.6's `AckVectorPayload` is tighter:
/// `codedAckVecSize` is a 7-bit field, masked to `0x7F` on decode, so
/// `ACK_VECTOR_MAX_ENTRIES` (127) is the real ceiling there, not 2048. The
/// crash-only decode target only notices if either allocation aborts the
/// process; this one asserts each decoder honours its own cap before it
/// allocates, which is the difference between rejecting a hostile datagram
/// and being killed by the OOM killer.
pub fn rdpeudp_ack_vector(data: &[u8]) {
    use ironrdp_core::{Encode as _, decode, encode_vec};
    use ironrdp_rdpeudp::pdu::v2_ack::ACK_VECTOR_MAX_ENTRIES;
    use ironrdp_rdpeudp::pdu::{AckVectorPayload, V1AckVectorHeader};

    /// The v1 cap from MS-RDPEUDP 2.2.2.7. `V1AckVectorHeader` is the only
    /// structure this bound actually governs; `AckVectorPayload` uses
    /// `ACK_VECTOR_MAX_ENTRIES` instead, see the function doc comment.
    const MAX_V1_ACK_VECTOR: usize = 2048;

    if let Ok(payload) = decode::<AckVectorPayload>(data) {
        assert!(
            payload.entries.len() <= ACK_VECTOR_MAX_ENTRIES,
            "decoded {} ACK vector entries, above the {ACK_VECTOR_MAX_ENTRIES}-entry cap",
            payload.entries.len()
        );

        // Re-encoding must not disagree about the length either: an encoder
        // that writes more than `size()` promised would overrun a caller's
        // buffer rather than return an error.
        if let Ok(encoded) = encode_vec(&payload) {
            assert_eq!(payload.size(), encoded.len(), "ACK vector size() disagrees with encode");
        }
    }

    if let Ok(header) = decode::<V1AckVectorHeader>(data) {
        assert!(
            header.elements.len() <= MAX_V1_ACK_VECTOR,
            "decoded {} v1 ACK vector elements, above the 2048 cap",
            header.elements.len()
        );
    }
}

/// Helper for [`message_decoding_invariants`].
///
/// On every successful `decode`, asserts that `Encode::size()` accurately
/// predicts how many bytes `encode` actually writes. Encodes into a buffer
/// deliberately larger than `pdu.size()` and compares the reported size
/// against the encoder's own return value (bytes actually written), not
/// against the length of a buffer sized FROM `pdu.size()` in the first
/// place: `ironrdp_core::encode_vec` allocates its buffer as
/// `vec![0; pdu.size()]` and returns that same buffer unchanged on success,
/// so comparing `pdu.size()` against `encode_vec(&pdu).len()` (an earlier
/// version of this assertion) is tautologically true by construction and
/// catches nothing, regardless of what `encode` actually wrote. Using
/// `ironrdp_core::encode` with headroom beyond `size()` sidesteps that: the
/// returned `written` count is the encoder's true output length, so a
/// `size()` that under- or over-reports is directly observable.
///
/// A framing-preservation property (does `decode`'s consumed byte count
/// match `encode`'s output length) was considered and rejected as the
/// oracle's invariant: it produces false positives against existing,
/// reachable-in-production code. `bitmap::rdp6::BitmapStream::decode`
/// deliberately consumes one fewer byte than its own `size()`/`encode()`
/// account for when RLE compression is off (a padding byte the type's real
/// caller, `ironrdp-graphics`'s top-level `decode()`, never checks for), so
/// decode-consumed length and size()/encode()'s length are two genuinely
/// different, both-valid properties for this type. The `size()`-vs-`written`
/// check below is immune to this class of type-specific asymmetry: it never
/// inspects decode's cursor position at all.
///
/// Distinct from [`pdu_round_trip`]: that oracle silently drops `Err` and
/// catches panics only. This oracle ASSERTS on the size contract, so a
/// violation aborts the fuzz iteration as a libFuzzer crash.
///
/// What this catches (that `pdu_round_trip` does not):
///
/// - `Encode::size()` lies about its own size (returns N but `encode` writes
///   M != N), causing buffer over-allocation or under-allocation in real
///   callers that size a buffer from `size()` before encoding into it.
///
/// What this does NOT catch (covered by other oracles):
///
/// - Decode-time panics or OOM (covered by `pdu_decode`).
/// - Re-decode equality after round-trip (covered by `pdu_round_trip`'s
///   silent-drop pattern; assertion-based re-decode is intentionally out of
///   scope here to keep the oracle's failure mode unambiguous).
macro_rules! decode_size_invariant_one {
    ($data:expr, $ty:ty) => {{
        use ironrdp_core::Encode as _;
        let mut cursor = ironrdp_core::ReadCursor::new($data);
        if let Ok(pdu) = ironrdp_core::decode_cursor::<$ty>(&mut cursor) {
            let size_reported = pdu.size();
            // Deliberately oversized: encode_vec's buffer is exactly
            // `size_reported` bytes, which would mask an over-write as a
            // panic/error rather than a comparable length. Headroom makes an
            // over-write directly observable in `written` instead.
            let mut buf = vec![0u8; size_reported.saturating_add(256)];
            if let Ok(written) = ironrdp_core::encode(&pdu, &mut buf) {
                assert!(
                    written == size_reported,
                    "{} violates Encode::size() contract: pdu.size() = {}, actual bytes written = {}",
                    ::core::any::type_name::<$ty>(),
                    size_reported,
                    written
                );
            }
        }
    }};
}

/// Message-decoding invariants oracle: for each PDU type, exercise the
/// `decode -> size() -> encode` pipeline and assert that the type's
/// reported `size()` matches the actual encoded length, encoding into
/// deliberately oversized buffers so an over-write is observable rather than
/// masked.
///
/// The property tested is the `Encode` trait's soundness contract: on any
/// decoder-accepted input, the decoded PDU's `size()` method must accurately
/// report the byte length `encode` will produce. Caller code uses `size()`
/// for buffer sizing (`ensure_size!`, `cast_length!`), so a violation
/// produces real downstream bugs (under-allocation -> truncated encode,
/// over-allocation -> wasted memory or buffer-overflow risk depending on
/// surrounding context).
///
/// The bug class is distinct from `pdu_round_trip`: that oracle catches
/// encoder panics on decoder-accepted inputs, while this one catches the
/// strictly weaker but distinct class of size-contract violations.
///
/// Type coverage matches `pdu_round_trip`: any input that exercises the
/// round-trip oracle's decoder set also exercises this oracle's
/// size-invariant assertion by construction.
pub fn message_decoding_invariants(data: &[u8]) {
    use ironrdp_pdu::mcs::{ConnectInitial, ConnectResponse, McsMessage};
    use ironrdp_pdu::nego::{ConnectionConfirm, ConnectionRequest};
    use ironrdp_pdu::rdp::capability_sets::CapabilitySet;
    use ironrdp_pdu::rdp::headers::ShareControlHeader;
    use ironrdp_pdu::rdp::{ClientInfoPdu, rdstls, server_error_info, server_license, server_redirection, vc};
    use ironrdp_pdu::x224::X224;
    use ironrdp_pdu::{bitmap, codecs, fast_path, gcc, input, pcb, surface_commands};

    // Connection-time PDUs
    decode_size_invariant_one!(data, X224<ConnectionRequest>);
    decode_size_invariant_one!(data, X224<ConnectionConfirm>);
    decode_size_invariant_one!(data, X224<McsMessage<'_>>);
    decode_size_invariant_one!(data, ConnectInitial);
    decode_size_invariant_one!(data, ConnectResponse);
    decode_size_invariant_one!(data, ClientInfoPdu);
    decode_size_invariant_one!(data, pcb::PreconnectionBlob);
    decode_size_invariant_one!(data, server_error_info::ServerSetErrorInfoPdu);
    decode_size_invariant_one!(data, server_redirection::ServerRedirectionPdu);
    decode_size_invariant_one!(data, server_redirection::StandardSecurityServerRedirection);
    decode_size_invariant_one!(data, rdstls::RdstlsCapabilities);
    decode_size_invariant_one!(data, rdstls::RdstlsPasswordAuthenticationRequest);
    decode_size_invariant_one!(data, rdstls::RdstlsAuthenticationResponse);

    // Capability sharing. `ShareControlHeader` transits through `CapabilitySet`'s
    // encoder via the Active variants, so the same encoder path exercises both.
    decode_size_invariant_one!(data, CapabilitySet);
    decode_size_invariant_one!(data, ShareControlHeader);

    // GCC blocks and conference creation
    decode_size_invariant_one!(data, gcc::ClientGccBlocks);
    decode_size_invariant_one!(data, gcc::ServerGccBlocks);
    decode_size_invariant_one!(data, gcc::ClientClusterData);
    decode_size_invariant_one!(data, gcc::ConferenceCreateRequest);
    decode_size_invariant_one!(data, gcc::ConferenceCreateResponse);

    // Licensing
    decode_size_invariant_one!(data, server_license::LicensePdu);

    // Virtual channel header
    decode_size_invariant_one!(data, vc::ChannelPduHeader);

    // Fast-path framing
    decode_size_invariant_one!(data, fast_path::FastPathHeader);
    decode_size_invariant_one!(data, fast_path::FastPathUpdatePdu<'_>);

    // Surface commands
    decode_size_invariant_one!(data, surface_commands::SurfaceCommand<'_>);
    decode_size_invariant_one!(data, surface_commands::SurfaceBitsPdu<'_>);
    decode_size_invariant_one!(data, surface_commands::FrameMarkerPdu);
    decode_size_invariant_one!(data, surface_commands::ExtendedBitmapDataPdu<'_>);
    decode_size_invariant_one!(data, surface_commands::BitmapDataHeader);

    // Codecs
    decode_size_invariant_one!(data, codecs::rfx::Block<'_>);

    // Input
    decode_size_invariant_one!(data, input::InputEventPdu);
    decode_size_invariant_one!(data, input::InputEvent);

    // Bitmap RDP6
    decode_size_invariant_one!(data, bitmap::rdp6::BitmapStream<'_>);
}

/// AVC444 decode-side wrapper fuzz oracle.
///
/// Sibling of [`egfx_avc420_decode`]. Fuzzes the IronRDP wrapper layer between
/// a wire `Avc444BitmapStream` and the consumer's `H264Decoder`. Targets the
/// AVC-length-prefix to Annex-B conversion, called unconditionally (without
/// the `is_avc_format` dispatch) on the raw input and on each of the two
/// underlying `Avc420BitmapStream`s (luma plus optional chroma) per
/// MS-RDPEGFX 2.2.4.4, so malformed length prefixes reach it.
///
/// The oracle runs three paths on each input:
///
/// - Direct: call `avc_to_annex_b(data)` on the raw fuzz input. This
///   exercises the wrapper on arbitrary byte distributions, including
///   inputs that do not parse as `Avc444BitmapStream`.
/// - Decode-chain path 1: try `Avc444BitmapStream::decode(data)`; on success
///   call `avc_to_annex_b(stream.stream1.data)`. Stream 1 is always the luma
///   stream; per MS-RDPEGFX 2.2.4.5, even when `encoding == LUMA_AND_CHROMA`
///   it decodes as the first of two disjoint `Avc420BitmapStream` byte
///   ranges, not combined with chroma. The two views stay separate until
///   YUV444 reconstruction runs downstream (section 3.3.8.3.2), outside this
///   oracle's scope.
/// - Decode-chain path 2: when `stream.stream2.is_some()`, also call
///   `avc_to_annex_b(stream2.data)`. Stream 2 carries the auxiliary chroma
///   data per the tagged-encoding split.
///
/// What this catches: panics in the wrapper, OOM via attacker-controlled
/// NAL length encoding inside either sub-stream, contract violations on the
/// produced Annex-B byte stream that downstream H264Decoder callers rely on,
/// and any framing slip in `Avc444BitmapStream::decode` that misallocates
/// `stream1` vs `stream2` byte ranges.
///
/// What this does NOT catch: OpenH264 itself (covered by OSS-Fuzz), the
/// post-OpenH264 YUV-to-RGBA conversion path in `OpenH264Decoder::decode`,
/// the AVC444 luma plus chroma packing on the encoder side, or cross-stream
/// state correlation (covered by a future multi-frame oracle).
pub fn egfx_avc444_decode(data: &[u8]) {
    use ironrdp_egfx::pdu::{Avc444BitmapStream, avc_to_annex_b};

    let _ = avc_to_annex_b(data);

    let mut cursor = ironrdp_core::ReadCursor::new(data);
    if let Ok(stream) = ironrdp_core::decode_cursor::<Avc444BitmapStream<'_>>(&mut cursor) {
        let _ = avc_to_annex_b(stream.stream1.data);
        if let Some(ref stream2) = stream.stream2 {
            let _ = avc_to_annex_b(stream2.data);
        }
    }
}

/// ZGFX decompression oracle.
///
/// ZGFX is the egfx-specific compression scheme defined in MS-RDPEGFX
/// 2.2.5.1-2.2.5.3 (segmentation and encoding) and 3.1.9.1 (RDP 8.0 Bulk
/// Compression processing rules). It is distinct from `ironrdp-bulk`'s
/// MPPC/NCRUSH/XCRUSH (those carry connection-level RDP traffic; ZGFX wraps
/// individual EGFX PDU payloads).
/// The implementation lives in `ironrdp-graphics::zgfx` and uses a
/// 2.5 MB sliding-window history.
///
/// Each iteration constructs a fresh `Decompressor` so history state does not
/// leak between fuzz inputs. The output buffer is local to the iteration.
///
/// What this catches: panics in the segmented-PDU parser, OOB reads/writes
/// in the LZ77-style match-copy path, decompression bombs that exhaust the
/// output buffer, corrupted-history paths that desynchronize the circular
/// buffer's read/write cursors.
///
/// What this does NOT catch: cross-iteration state (history reuse across
/// PDU sequences). The multi-frame oracle target under #1316 covers that
/// shape when it lands. A memory-budget overlay is also planned once the
/// shape question on #1120 is settled; the panic/sanitizer-only oracle here
/// is the interim baseline.
pub fn egfx_zgfx_decompress(data: &[u8]) {
    use ironrdp_graphics::zgfx::Decompressor;

    let mut decompressor = Decompressor::new();
    let mut output = Vec::new();
    let _ = decompressor.decompress(data, &mut output);
}

/// Panic and sanitizer oracle for the Alpha codec decoder ([MS-RDPEGFX 2.2.4.3]).
///
/// The first four bytes choose the bitmap width and height, so the fuzzer can reach runs that
/// overrun or undershoot the area as well as the extended run-length encodings.
///
/// [MS-RDPEGFX 2.2.4.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/4c14f2a6-a025-476f-aa33-30f1718bd015
pub fn egfx_alpha_decode(data: &[u8]) {
    let [w0, w1, h0, h1, stream @ ..] = data else {
        return;
    };
    let width = u16::from_le_bytes([*w0, *w1]);
    let height = u16::from_le_bytes([*h0, *h1]);
    let area = usize::from(width) * usize::from(height);

    // oracle: spec MS-RDPEGFX §2.2.4.3 (the segments MUST encode exactly the bitmap area, top-left to
    // bottom-right)
    let mut covered = 0usize;
    let result = ironrdp_graphics::alpha::decode(stream, width, height, |first_pixel, run| {
        assert_eq!(first_pixel, covered, "runs are contiguous");
        covered += run.len();
    });
    if result.is_ok() {
        assert_eq!(covered, area, "a decoded stream covers the whole bitmap");
    }
}

/// Panic and sanitizer oracle for the RemoteFX message parser and tile decoder
/// ([MS-RDPRFX 2.2.2]), as the EGFX client runs them on `RDPGFX_CODECID_CAVIDEO` payloads.
///
/// [MS-RDPRFX 2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/edd6c368-4f39-420a-bf14-a0e83c654ab7
pub fn egfx_rfx_decode(data: &[u8]) {
    use ironrdp_graphics::rfx::{MAX_TILES_PER_MESSAGE, MessageDecoder, TILE_RGBA_LEN, TileDecoder};

    let Ok(message) = MessageDecoder::new().parse(data) else {
        return;
    };
    // oracle: mutant (a parsed message past the documented tile limit)
    assert!(message.tile_count() <= MAX_TILES_PER_MESSAGE);

    let mut tiles = TileDecoder::new();
    for frame in &message.frames {
        let tile_set = &frame.tile_set;
        for tile in &tile_set.tiles {
            if let Ok(pixels) = tiles.decode(tile, &tile_set.quants, tile_set.entropy_algorithm) {
                // oracle: spec MS-RDPRFX §3.1.8.1.1 (a tile is 64x64 pixels)
                assert_eq!(pixels.len(), TILE_RGBA_LEN);
            }
        }
    }
}

/// Panic, sanitizer, and differential executor oracle for the RemoteFX Progressive decoder
/// ([MS-RDPEGFX 2.2.4.2]).
///
/// The first four bytes choose the surface width and height, and the rest is fed as a progressive
/// bitmap stream to the sequential decoder and two distinct [`TileExecutor`] implementations.
///
/// # Panics
///
/// Panics (reporting the bug to libFuzzer) when an executor decoder disagrees with the sequential
/// decoder on success, decoded tiles, or error message.
///
/// [MS-RDPEGFX 2.2.4.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/fc5e73c6-5321-41f7-ac00-027f7517a7a5
#[expect(clippy::panic, reason = "panic is the libFuzzer bug-reporting mechanism")]
pub fn egfx_progressive_decode(data: &[u8]) {
    use ironrdp_graphics::progressive::{ProgressiveDecoder, TileExecutor, TileJob};

    struct ReverseExecutor;
    impl TileExecutor for ReverseExecutor {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            for job in jobs.iter_mut().rev() {
                job.run();
            }
        }
    }

    struct PartialDoubleExecutor;
    impl TileExecutor for PartialDoubleExecutor {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            for job in jobs.iter_mut().step_by(2) {
                job.run();
                job.run();
            }
        }
    }

    let [w0, w1, h0, h1, stream @ ..] = data else {
        return;
    };
    let width = u16::from_le_bytes([*w0, *w1]);
    let height = u16::from_le_bytes([*h0, *h1]);

    let mut serial = ProgressiveDecoder::new();
    let mut reverse = ProgressiveDecoder::with_executor(Box::new(ReverseExecutor));
    let mut partial = ProgressiveDecoder::with_executor(Box::new(PartialDoubleExecutor));

    let expected = serial.decode_bitmap(1, 0, width, height, stream);
    let results = [
        ("reverse", reverse.decode_bitmap(1, 0, width, height, stream)),
        ("partial_double", partial.decode_bitmap(1, 0, width, height, stream)),
    ];

    // oracle: mutant executor/serial decode divergence or wire-order error mismatch on untrusted input
    for (name, res) in results {
        match (&expected, res) {
            (Ok(expected_tiles), Ok(actual_tiles)) => {
                assert_eq!(actual_tiles.len(), expected_tiles.len(), "{name}: tile count mismatch");
                for (a, b) in actual_tiles.iter().zip(expected_tiles.iter()) {
                    assert_eq!(
                        (a.x_idx, a.y_idx, &a.update_rectangles, &a.pixels),
                        (b.x_idx, b.y_idx, &b.update_rectangles, &b.pixels),
                        "{name}: decoded tile mismatch"
                    );
                }
            }
            (Err(expected_err), Err(actual_err)) => {
                assert_eq!(
                    actual_err.to_string(),
                    expected_err.to_string(),
                    "{name}: error mismatch"
                );
            }
            (Ok(_), Err(actual_err)) => {
                panic!("{name}: executor failed where serial succeeded: {actual_err}");
            }
            (Err(expected_err), Ok(_)) => {
                panic!("{name}: executor succeeded where serial failed: {expected_err}");
            }
        }
    }
}

/// Surface-lifecycle state-machine oracle for the EGFX graphics pipeline client.
///
/// Sibling of [`egfx_multi_frame`] with two distinct properties:
///
/// 1. The PDU stream is narrowed to a `SurfaceLifecyclePdu` enum containing
///    the seven variants relevant to surface lifecycle (`ResetGraphics`,
///    `CreateSurface`, `DeleteSurface`, `MapSurfaceToOutput`, `StartFrame`,
///    `EndFrame`, `FrameAcknowledge`), raising the density of relevant PDUs
///    per iteration compared with [`egfx_multi_frame`]'s broad `Vec<GfxPdu>`
///    shape. Two of the seven do not themselves affect modeled state:
///    `FrameAcknowledge` is a client-to-server PDU with no arm in the
///    client's receive path, included as legitimate hostile-server input
///    rather than for its own state effect; `StartFrame` is unmodeled for
///    the reason given below.
///
/// 2. The oracle maintains a parallel `ExpectedState` model alongside the
///    client. For each PDU, the model is updated to mirror the client's
///    documented state transition, and after dispatch the client's observable
///    state (via the public `get_surface` and `total_frames_decoded` getters)
///    is asserted against the model.
///
/// This catches a different bug class from [`egfx_multi_frame`]'s panic /
/// sanitizer oracle: logic bugs in state transitions that produce wrong but
/// non-crashing observable state. Examples:
///
/// - Client retains a surface after `DeleteSurface` (model removed it, client did not).
/// - Client clobbers `is_mapped` on a surface that did not receive `MapSurfaceToOutput`.
/// - Client drops a surface on `ResetGraphics`.
/// - Client increments `total_frames_decoded` on a PDU other than `EndFrame`.
///
/// The model encodes the implementation's current documented behavior (e.g.,
/// `CreateSurface` with `width == 0` or `height == 0` is silently skipped per
/// `handle_create_surface`), so the oracle catches drift from that behavior.
///
/// What this does NOT catch: state transitions that exist only in private
/// fields without a public getter (e.g., `current_frame_id`, `frames_queued`).
/// Wiring observable access to those fields is a separate egfx-public-API
/// change, out of scope here.
///
/// # Panics
///
/// Panics (reporting the bug to libFuzzer) when:
/// - the client retains a surface the model removed (assertion on
///   `client.get_surface` returning `Some` when expected was `None`), or
/// - any field of a tracked surface diverges from the expected model after
///   dispatch (id, width, height, pixel_format, is_mapped, origin), or
/// - `client.total_frames_decoded()` diverges from the expected counter.
#[expect(clippy::panic, reason = "panic is the libFuzzer bug-reporting mechanism")]
pub fn egfx_surface_state(data: &[u8]) {
    use std::collections::{BTreeMap, BTreeSet};

    use arbitrary::{Arbitrary as _, Unstructured};
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::pdu::{
        CreateSurfacePdu, DeleteSurfacePdu, EndFramePdu, FrameAcknowledgePdu, GfxPdu, MapSurfaceToOutputPdu,
        PixelFormat, ResetGraphicsPdu, StartFramePdu,
    };
    use ironrdp_graphics::zgfx::wrap_uncompressed;

    /// No-op handler. Every callback default-impls in the trait.
    struct NoOpHandler;
    impl GraphicsPipelineHandler for NoOpHandler {}

    /// Narrowed PDU set: only the variants that affect observable surface or
    /// frame-counter state. The encoder rejects out-of-range fields on some of
    /// these (e.g., u32 dimensions on `ResetGraphics`); the oracle skips PDUs
    /// the encoder cannot serialize so the expected-state mirror never gets
    /// out of sync with what the client actually dispatched.
    #[derive(arbitrary::Arbitrary, Debug)]
    enum SurfaceLifecyclePdu {
        ResetGraphics(ResetGraphicsPdu),
        CreateSurface(CreateSurfacePdu),
        DeleteSurface(DeleteSurfacePdu),
        MapSurfaceToOutput(MapSurfaceToOutputPdu),
        StartFrame(StartFramePdu),
        EndFrame(EndFramePdu),
        FrameAcknowledge(FrameAcknowledgePdu),
    }

    impl SurfaceLifecyclePdu {
        fn into_gfx_pdu(self) -> GfxPdu {
            match self {
                Self::ResetGraphics(p) => GfxPdu::ResetGraphics(p),
                Self::CreateSurface(p) => GfxPdu::CreateSurface(p),
                Self::DeleteSurface(p) => GfxPdu::DeleteSurface(p),
                Self::MapSurfaceToOutput(p) => GfxPdu::MapSurfaceToOutput(p),
                Self::StartFrame(p) => GfxPdu::StartFrame(p),
                Self::EndFrame(p) => GfxPdu::EndFrame(p),
                Self::FrameAcknowledge(p) => GfxPdu::FrameAcknowledge(p),
            }
        }
    }

    /// Mirror of the client's observable per-surface state.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ExpectedSurface {
        width: u16,
        height: u16,
        pixel_format: PixelFormat,
        is_mapped: bool,
        output_origin_x: u32,
        output_origin_y: u32,
    }

    /// Mirror of the client's full observable state. Only fields with public
    /// getters on `GraphicsPipelineClient` are tracked.
    #[derive(Debug, Default)]
    struct ExpectedState {
        surfaces: BTreeMap<u16, ExpectedSurface>,
        /// Every surface id `CreateSurface` has ever inserted into `surfaces`,
        /// kept even after removal. `surfaces` alone cannot drive the
        /// post-dispatch absence check: once an id is removed it is gone from
        /// the map, so iterating the map only ever asserts presence.
        known_surface_ids: BTreeSet<u16>,
        total_frames_decoded: u32,
    }

    impl ExpectedState {
        /// Apply a successfully-encoded PDU to the model. Mirrors
        /// `GraphicsPipelineClient`'s `handle_*` methods exactly.
        fn apply(&mut self, pdu: &GfxPdu) {
            match pdu {
                GfxPdu::ResetGraphics(_) => {
                    // MS-RDPEGFX 3.3.5.14: a reset resizes only the Graphics Output Buffer, so
                    // surfaces outlive it with their mappings. `total_frames_decoded` is NOT reset
                    // (running counter survives).
                }
                GfxPdu::CreateSurface(p) => {
                    // Per `handle_create_surface`: zero-dimension surfaces are silently
                    // dropped with a warn log. The model mirrors that skip.
                    if p.width == 0 || p.height == 0 {
                        return;
                    }
                    self.surfaces.insert(
                        p.surface_id,
                        ExpectedSurface {
                            width: p.width,
                            height: p.height,
                            pixel_format: p.pixel_format,
                            is_mapped: false,
                            output_origin_x: 0,
                            output_origin_y: 0,
                        },
                    );
                    self.known_surface_ids.insert(p.surface_id);
                }
                GfxPdu::DeleteSurface(p) => {
                    self.surfaces.remove(&p.surface_id);
                }
                GfxPdu::MapSurfaceToOutput(p) => {
                    if let Some(s) = self.surfaces.get_mut(&p.surface_id) {
                        s.is_mapped = true;
                        s.output_origin_x = p.output_origin_x;
                        s.output_origin_y = p.output_origin_y;
                    }
                }
                GfxPdu::EndFrame(_) => {
                    // Per `handle_end_frame`: increments `total_frames_decoded`
                    // unconditionally. `wrapping_add` matches the implementation.
                    self.total_frames_decoded = self.total_frames_decoded.wrapping_add(1);
                }
                _ => {}
            }
        }
    }

    let mut unstructured = Unstructured::new(data);
    let Ok(pdus) = Vec::<SurfaceLifecyclePdu>::arbitrary(&mut unstructured) else {
        return;
    };

    let mut client = GraphicsPipelineClient::new(Box::new(NoOpHandler), None);
    const FUZZ_CHANNEL_ID: u32 = 0;
    let _ = client.start(FUZZ_CHANNEL_ID);

    let mut expected = ExpectedState::default();

    // `ResetGraphicsPdu::size()` computes padding as a fixed 332-byte budget
    // minus the fixed part (12 bytes) minus 20 bytes per monitor, with no
    // saturating/checked subtraction: more than 16 monitors underflows and
    // panics inside the encoder. That is a pre-existing ironrdp-egfx defect,
    // already reachable from the sibling `egfx_multi_frame` target, not
    // something this state-machine oracle is trying to catch; without a
    // bound here this target's narrower 7-variant set would report it far
    // more often than that sibling does. Mirrors the decoder's own
    // `MONITOR_COUNT_MAX`, so a bounded PDU is decodable too.
    const RESET_GRAPHICS_MONITOR_COUNT_MAX: usize = 16;

    for shape in pdus {
        let mut pdu = shape.into_gfx_pdu();
        if let GfxPdu::ResetGraphics(reset) = &mut pdu {
            reset.monitors.truncate(RESET_GRAPHICS_MONITOR_COUNT_MAX);
        }

        // Encode first. If encoding rejects the Arbitrary-generated value the
        // dispatcher will never see this PDU, so the expected state stays put.
        let Ok(pdu_bytes) = encode_vec(&pdu) else {
            continue;
        };

        // Decode the encoded bytes back before mirroring the transition.
        // Encoding some fields unchecked while decoding validates them (for
        // example `ResetGraphics`'s width/height against MS-RDPEGFX's 32766
        // bound) means encode success alone does not prove the client will
        // dispatch the PDU: `client.process` decodes internally too, and
        // rejects the same bytes this would. Applying the model transition
        // on encode success alone would desync it from a PDU the client
        // never actually processed.
        let Ok(_) = decode::<GfxPdu>(&pdu_bytes) else {
            continue;
        };

        // Mirror the expected transition before dispatch so post-dispatch
        // assertions compare like-to-like.
        expected.apply(&pdu);

        // Dispatch through the same public path production traffic takes.
        let payload = wrap_uncompressed(&pdu_bytes);
        let _ = client.process(FUZZ_CHANNEL_ID, &payload);

        // Assert observable per-surface state matches the model, in both
        // directions: a modeled surface must be present with matching
        // fields, and an id the model has removed must be absent from the
        // client. Iterating `known_surface_ids` rather than `surfaces`
        // covers the removed case too, since a removed id has no entry
        // left in `surfaces` to iterate.
        for &id in &expected.known_surface_ids {
            match (expected.surfaces.get(&id), client.get_surface(id)) {
                (Some(expected_surface), Some(actual)) => {
                    assert_eq!(actual.id, id, "surface id mismatch");
                    assert_eq!(actual.width, expected_surface.width, "surface {id} width mismatch");
                    assert_eq!(actual.height, expected_surface.height, "surface {id} height mismatch");
                    assert_eq!(
                        actual.pixel_format, expected_surface.pixel_format,
                        "surface {id} pixel_format mismatch"
                    );
                    assert_eq!(
                        actual.is_mapped, expected_surface.is_mapped,
                        "surface {id} is_mapped mismatch"
                    );
                    assert_eq!(
                        actual.output_origin_x, expected_surface.output_origin_x,
                        "surface {id} output_origin_x mismatch"
                    );
                    assert_eq!(
                        actual.output_origin_y, expected_surface.output_origin_y,
                        "surface {id} output_origin_y mismatch"
                    );
                }
                (None, None) => {}
                (Some(_), None) => panic!("expected surface {id} present after PDU; client has none"),
                (None, Some(_)) => panic!("expected surface {id} removed after PDU; client still has it"),
            }
        }

        // Assert the running frame counter.
        assert_eq!(
            client.total_frames_decoded(),
            expected.total_frames_decoded,
            "total_frames_decoded mismatch"
        );
    }
}

/// Wave codec oracle for audio output and input.
///
/// The input starts with a `WAVEFORMATEX` (with its extra bytes) selecting the codec and its
/// parameters, followed by wave data. Decoding hostile wave data, and re-encoding what it decoded
/// to, must not panic for any format the codecs accept.
pub fn rdpsnd_codec_decode(data: &[u8]) {
    use ironrdp_core::{Decode as _, ReadCursor};
    use ironrdp_rdpsnd::codec::{AudioDecoder, AudioEncoder};
    use ironrdp_rdpsnd::pdu::AudioFormat;

    let mut cursor = ReadCursor::new(data);
    let Ok(format) = AudioFormat::decode(&mut cursor) else {
        return;
    };
    let Ok(mut decoder) = AudioDecoder::new(&format) else {
        return;
    };
    let mut pcm = Vec::new();
    let _ = decoder.decode(cursor.remaining(), &mut pcm);

    if let Ok(mut encoder) = AudioEncoder::new(&format) {
        let mut encoded = Vec::new();
        encoder.encode(&pcm, &mut encoded);
    }
}

/// Panic oracle for the NSCodec decoder ([MS-RDPNSC 2.2.2]).
///
/// The first two bytes give the width and height, kept below 256 so the planes the decoder
/// allocates stay small; the rest is the compressed bitmap stream.
/// A successful decode must yield four bytes per pixel.
///
/// [MS-RDPNSC 2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpnsc/412416a7-6721-440d-ac4b-1d1311c85cb5
pub fn nscodec_decode(data: &[u8]) {
    let [width, height, stream @ ..] = data else {
        return;
    };
    let (width, height) = (u16::from(*width), u16::from(*height));
    if let Ok(pixels) = ironrdp_graphics::nscodec::decode(stream, width, height) {
        assert_eq!(pixels.len(), usize::from(width) * usize::from(height) * 4);
    }
}

/// ClearCodec decoder oracle ([MS-RDPEGFX 2.2.4.1] CLEARCODEC_BITMAP_STREAM).
///
/// The input holds the width, the height and two streams, so that the second one can use what the first one cached.
/// Decoding a stream in place must give the pixels of a separate bitmap, and leave everything around them alone.
/// Without a bitmap to compare with, it must leave all of them alone.
///
/// [MS-RDPEGFX 2.2.4.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f6c8a114-eaba-489f-9626-f41ad27a19b1
pub fn clearcodec_decode(data: &[u8]) {
    use ironrdp_graphics::clearcodec::ClearCodecDecoder;

    // oracle: mutant that decodes in place with other colors, rows or limits than into a bitmap, or that writes outside
    // the target.
    // Both ways share the code that paints the layers, so this does not decide the colors themselves.
    const MARGIN: usize = 3;
    const UNTOUCHED: [u8; 4] = [0x5A; 4];

    let [width, height, first_length, streams @ ..] = data else {
        return;
    };
    let (width, height) = (u16::from(*width), u16::from(*height));
    let (first, second) = streams.split_at(usize::from(*first_length).min(streams.len()));
    let stride = usize::from(width) + MARGIN;
    let (mut separate, mut in_place) = (ClearCodecDecoder::new(), ClearCodecDecoder::new());
    for stream in [first, second] {
        let mut surface = UNTOUCHED.repeat(stride * usize::from(height));
        let painted = in_place
            .decode_in_place(stream, width, height, || Some((surface.as_mut_slice(), stride)))
            .expect("a stream that was checked can be painted");
        let expected = separate.decode(stream, width, height);
        if painted {
            let bitmap = expected.expect("a stream that is painted is valid");
            let rows = bitmap.chunks_exact(usize::from(width) * 4);
            for (row, painted_row) in rows.zip(surface.chunks_exact(stride * 4)) {
                let (inside, margin) = painted_row.split_at(row.len());
                assert!(
                    inside
                        .chunks_exact(4)
                        .zip(row.chunks_exact(4))
                        .all(|(rgba, bgra)| rgba == [bgra[2], bgra[1], bgra[0], bgra[3]])
                );
                assert!(margin.chunks_exact(4).all(|pixel| pixel == UNTOUCHED));
            }
        } else {
            assert!(surface.chunks_exact(4).all(|pixel| pixel == UNTOUCHED));
            // Keep the caches of both decoders the same.
            let _ = in_place.decode(stream, width, height);
        }
    }
}

/// Multiparty channel oracle ([MS-RDPEMC]).
///
/// Decodes the input as a channel message of packed orders and feeds it to the client and server
/// processors; every order decoded must encode and decode back to an equal order.
///
/// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
pub fn encomsp_decode(data: &[u8]) {
    use ironrdp_assistance::encomsp::client::{EncomspClient, EncomspClientHandler};
    use ironrdp_assistance::encomsp::pdu::{ChangeParticipantControlLevelPdu, EncomspOrder, decode_orders};
    use ironrdp_assistance::encomsp::server::{EncomspServer, EncomspServerHandler};
    use ironrdp_svc::SvcProcessor as _;

    if let Ok(orders) = decode_orders(data) {
        for order in orders {
            // A decoded order is never larger than the bytes it came from, so its ORDER_HDR Length fits.
            let encoded = ironrdp_core::encode_vec(&order).expect("a decoded encomsp order must encode");
            let decoded: EncomspOrder = ironrdp_core::decode(&encoded).expect("an encoded encomsp order must decode");
            assert_eq!(decoded, order, "an encomsp order changed across encoding and decoding");
        }
    }

    let _ = EncomspClient::new(Box::new(FuzzEncomspHandler)).process(data);
    let _ = EncomspServer::new(Box::new(FuzzEncomspHandler)).process(data);
    return;

    #[derive(Debug)]
    struct FuzzEncomspHandler;

    impl EncomspClientHandler for FuzzEncomspHandler {}

    impl EncomspServerHandler for FuzzEncomspHandler {
        fn change_participant_control_level(&mut self, _pdu: ChangeParticipantControlLevelPdu) -> Vec<EncomspOrder> {
            Vec::new()
        }
    }
}

/// Keyboard layout oracle.
///
/// The first two bytes pick a layout; each following pair is a scancode and flags: bit 0 the `E0`
/// prefix, bit 1 the `E1` prefix, bit 2 a release, and bit 3 a Synchronize event whose lock keys are
/// bits 4 to 7. A key that types text is never also a pending dead key, and only held keys come up.
pub fn keyboard_layout_events(data: &[u8]) {
    use ironrdp_keyboard_layout::{Keyboard, Layout, LockKeys, Scancode};

    let [high, low, events @ ..] = data else {
        return;
    };
    let count = Layout::all().count();
    let index = usize::from(u16::from_be_bytes([*high, *low])) % count;
    let layout = Layout::all().nth(index).expect("the index is below the layout count");
    let mut keyboard = Keyboard::new(layout);
    let mut held = std::collections::HashSet::new();
    for event in events.chunks_exact(2) {
        let [code, flags] = [event[0], event[1]];
        if flags & 0x08 != 0 {
            keyboard.synchronize(LockKeys {
                caps_lock: flags & 0x10 != 0,
                num_lock: flags & 0x20 != 0,
                scroll_lock: flags & 0x40 != 0,
                kana_lock: flags & 0x80 != 0,
            });
            held.clear();
            continue;
        }
        let scancode = Scancode {
            code,
            extended: flags & 0x01 != 0,
            extended1: flags & 0x02 != 0,
        };
        // Both prefix flags name the E1 key, as they do for the keyboard.
        if flags & 0x04 != 0 {
            let released = keyboard.release(scancode).is_some();
            assert_eq!(released, held.remove(&scancode.prefixed()));
        } else if let Some(down) = keyboard.press(scancode) {
            assert!(down.dead.is_none() || down.text.is_empty());
            held.insert(scancode.prefixed());
        }
    }
}

/// Drawing order oracle ([MS-RDPEGDI] 2.2.2).
///
/// The first byte picks the framing (slow-path or Fast-Path Orders update). The rest is an orders
/// update; one decoder then reads it a second time, so orders decode against the primary-order
/// state the first pass left behind, as consecutive updates do. A first pass that fails leaves the
/// decoder failed, so the decoder is reset before the second pass in that case.
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
pub fn drawing_orders_decode(data: &[u8]) {
    use ironrdp_core::ReadCursor;
    use ironrdp_pdu::orders::OrderDecoder;

    let Some((&selector, update)) = data.split_first() else {
        return;
    };
    let mut decoder = OrderDecoder::new();
    for _ in 0..2 {
        let mut src = ReadCursor::new(update);
        let result = if selector & 0x01 == 0 {
            decoder.decode_slow_path_update(&mut src)
        } else {
            decoder.decode_fast_path_update(&mut src)
        };
        if result.is_err() {
            decoder.reset();
        }
    }
}

/// Remote Assistance oracle ([MS-RA], [MS-RAI]).
///
/// Feeds the input to the invitation parser, as text and as bytes, to the expert blob parser, to the PassStub decryption,
/// to the channel PDU decoder, and to both channel processors after their handshakes started.
pub fn remdesk_decode(data: &[u8]) {
    use ironrdp_assistance::invitation::{ExpertBlob, Invitation, decrypt_pass_stub};
    use ironrdp_assistance::remdesk::{
        RaErrorCode, RaProtocolVersion, RemdeskClient, RemdeskClientConfig, RemdeskClientHandler, RemdeskPdu,
        RemdeskServer, RemdeskServerHandler,
    };
    use ironrdp_svc::SvcProcessor as _;

    let _ = Invitation::parse_bytes(data, Some("password"));
    if let Ok(text) = core::str::from_utf8(data) {
        let _ = Invitation::parse(text, None);
        let _ = ExpertBlob::parse(text);
    }
    let _ = decrypt_pass_stub("password", data);
    let _ = ironrdp_core::decode::<RemdeskPdu>(data);

    for version in [RaProtocolVersion::V1, RaProtocolVersion::V2] {
        let config = RemdeskClientConfig {
            version,
            ra_connection_string: "connection".to_owned(),
            expert_name: "expert".to_owned(),
            encrypted_pass_stub: vec![0; 16],
        };
        let mut client = RemdeskClient::new(config, Box::new(FuzzRemdeskHandler));
        let _ = client.start();
        let _ = client.process(data);
    }

    let mut server = RemdeskServer::new(Box::new(FuzzRemdeskHandler));
    let _ = server.start();
    let _ = server.process(data);
    return;

    struct FuzzRemdeskHandler;

    impl RemdeskClientHandler for FuzzRemdeskHandler {}

    impl RemdeskServerHandler for FuzzRemdeskHandler {
        fn authenticate(&mut self, _ra_connection_string: &str, _expert_blob: &str) -> RaErrorCode {
            RaErrorCode::NO_ERROR
        }

        fn verify_password(&mut self, _expert_blob: &str, _encrypted_password: Option<&[u8]>) -> RaErrorCode {
            RaErrorCode::NO_ERROR
        }
    }
}

/// Decodes hostile bytes as each Nano transport wire structure, and re-decodes what the encoder writes back.
///
/// A structure the decoder accepts must encode again into bytes it accepts and that read back the same.
/// The encoder writes the structure alone; where the decoder also checks the bytes around it, they are added back as
/// the wire carries them before the second decode.
pub fn rdpnano_pdu_round_trip(data: &[u8]) {
    use ironrdp_rdpnano::{
        bridge, conctrl, fec, fin, handshake, keepalive, mux, prober, rate_init, rtp, sequencer, signaling, smiles,
        stream_header, urcp,
    };

    /// A channel transfer request shorter than this is refused by the client, so a host pads a short one.
    const CHANNEL_TRANSFER_REQUEST_MIN_SIZE: usize = 16;

    macro_rules! round_trip {
        ($payload:expr, $ty:ty) => {
            round_trip!($payload, $ty, |_: &mut Vec<u8>| {})
        };
        ($payload:expr, $ty:ty, $frame:expr) => {{
            if let Ok(pdu) = ironrdp_core::decode::<$ty>($payload) {
                let mut encoded = ironrdp_core::encode_vec(&pdu)
                    .unwrap_or_else(|e| panic!("{}: decoded value failed to encode: {e}", stringify!($ty)));
                ($frame)(&mut encoded);
                let again = ironrdp_core::decode::<$ty>(&encoded)
                    .unwrap_or_else(|e| panic!("{}: encoded bytes failed to decode: {e}", stringify!($ty)));
                assert_eq!(pdu, again, "{}: round trip changed the value", stringify!($ty));
            }
        }};
    }

    let Some((selector, payload)) = data.split_first() else {
        return;
    };

    match selector % 28 {
        0 => round_trip!(payload, bridge::SharedPortClose),
        1 => round_trip!(payload, conctrl::CapsAdvertisePdu),
        2 => round_trip!(payload, conctrl::CapsConfirmPdu),
        3 => round_trip!(payload, conctrl::ChannelTransferRequestPdu, |encoded: &mut Vec<u8>| {
            encoded.resize(encoded.len().max(CHANNEL_TRANSFER_REQUEST_MIN_SIZE), 0);
        }),
        4 => round_trip!(payload, conctrl::ChannelTransferResponsePdu),
        5 => round_trip!(payload, conctrl::ConnectionControlCaps),
        6 => round_trip!(payload, conctrl::MultitransportInitiate),
        7 => round_trip!(payload, conctrl::MultitransportInitiatePdu),
        8 => round_trip!(payload, conctrl::MultitransportResponsePdu),
        // The header is followed by its symbol, which the decoder requires but does not keep.
        9 => round_trip!(payload, fec::FecSymbolHeader, |encoded: &mut Vec<u8>| {
            encoded.resize(fec::HEADER_SIZE + fec::SYMBOL_SIZE, 0);
        }),
        10 => round_trip!(payload, fin::FinPdu),
        11 => round_trip!(payload, handshake::ConnectionHandshakePdu),
        12 => round_trip!(payload, keepalive::KeepAlivePdu),
        13 => round_trip!(payload, mux::MuxControlPdu),
        14 => round_trip!(payload, prober::ProberPdu),
        15 => round_trip!(payload, rate_init::RateControlInitPdu),
        16 => round_trip!(payload, rtp::RtpPacket<'_>),
        17 => round_trip!(payload, sequencer::SequencerHeader),
        18 => round_trip!(payload, signaling::IceInfoPdu),
        19 => round_trip!(payload, signaling::ListenerOpenRequest),
        20 => round_trip!(payload, signaling::RendezvousOpen),
        21 => round_trip!(payload, signaling::SideTransportConfigPdu),
        22 => round_trip!(payload, smiles::SmilesHeader),
        23 => round_trip!(payload, stream_header::StreamIntegrityHeader),
        24 => round_trip!(payload, urcp::FecAck),
        25 => round_trip!(payload, urcp::UrcpAck),
        26 => round_trip!(payload, urcp::UrcpPacket),
        _ => {
            let mut packet = payload.to_vec();
            let _ = ironrdp_rdpnano::raw_udp::decode_packet(&mut packet);
        }
    }
}

/// Feeds datagrams a peer supplies to the receive path of the Nano transport's SRTP filter, alone and under a Nano
/// connection, and runs the same bytes through the filter's sender.
///
/// The input is a sequence of records: a selector byte, a big-endian 16-bit length, and that many datagram bytes (fewer
/// when the input ends first).
/// The selector modulo 3 picks the profile; the selector divided by 3, modulo 4, feeds the bytes to the receiver,
/// protects them with the sender of the receiver's direction then unprotects them, feeds them, as they are and
/// protected by the peer's sender, to a server connection over the filter with `AES128_CM_HMAC_SHA1_80`, or feeds them
/// to the receiver's SRTCP path, as they are and protected by an SRTCP sender of the receiver's direction.
///
/// Nothing may panic, and since only a packet that authenticates moves a receiver, a receiver must restore every
/// packet its sender protected, in order, after any forged datagrams, and must refuse it the second time.
/// The SRTCP path must restore every RTCP packet the SRTCP sender protected unless it tracks too many sender SSRCs,
/// refuse it the second time, and refuse what is not RTCP.
pub fn rdpnano_srtp(data: &[u8]) {
    use ironrdp_rdpnano::srtp::{SrtcpSender, SrtpError, SrtpProfile};
    use ironrdp_rdpnano::srtp_filter::{SrtpFilterError, SrtpFilterReceiver, SrtpFilterSender};
    use ironrdp_rdpnano::{ConnectionConfig, NanoConnection, Role, rtp};

    const PROFILES: [SrtpProfile; 3] = [
        SrtpProfile::Aes128CmHmacSha1_80,
        SrtpProfile::AeadAes128Gcm,
        SrtpProfile::AeadAes256Gcm,
    ];

    let material: Vec<u8> = (0..=u8::MAX).collect();
    // Direction 0 keys `contexts`, direction 1 the connection's sends and direction 2 its receives.
    let keys = |profile: SrtpProfile, direction: usize| {
        let key = &material[direction * 64..][..profile.master_key_len()];
        let salt = &material[direction * 64 + 32..][..profile.master_salt_len()];
        (key, salt)
    };
    let sender = |profile: SrtpProfile, direction: usize| {
        let (key, salt) = keys(profile, direction);
        SrtpFilterSender::new(profile, key, salt).expect("SRTP keys")
    };
    let receiver = |profile: SrtpProfile, direction: usize| {
        let (key, salt) = keys(profile, direction);
        SrtpFilterReceiver::new(profile, key, salt).expect("SRTP keys")
    };
    // Arbitrary input may authenticate under these fixed keys, so it goes to a probe receiver of its own: a round
    // trip's receiver sees only what its sender protected.
    let mut contexts = PROFILES.map(|profile| {
        let (key, salt) = keys(profile, 0);
        let rtcp_sender = SrtcpSender::with_master_key(profile, key, salt).expect("SRTCP keys");
        (
            sender(profile, 0),
            receiver(profile, 0),
            rtcp_sender,
            receiver(profile, 0),
        )
    });
    let connection_profile = SrtpProfile::Aes128CmHmacSha1_80;
    let mut connection = NanoConnection::with_srtp(
        ConnectionConfig::new(Role::Server, 0),
        sender(connection_profile, 1),
        receiver(connection_profile, 2),
    );
    let mut peer = sender(connection_profile, 2);

    let mut rest = data;
    while let [selector, high, low, tail @ ..] = rest {
        let len = usize::from(u16::from_be_bytes([*high, *low])).min(tail.len());
        let (datagram, tail) = tail.split_at(len);
        rest = tail;
        let (sender, receiver, rtcp_sender, probe) = &mut contexts[usize::from(*selector % 3)];

        match *selector / 3 % 4 {
            0 => drop(probe.unprotect(datagram)),
            1 => {
                if let Ok(protected) = sender.protect(datagram) {
                    let unprotected = receiver
                        .unprotect(&protected)
                        .expect("the receiver unprotects the next packet its sender protected");
                    assert_eq!(unprotected, datagram, "an SRTP filter round trip changed the datagram");
                    assert!(
                        receiver.unprotect(&protected).is_err(),
                        "the receiver accepted a replay"
                    );
                }
            }
            2 => {
                let _ = connection.handle_datagram(0, datagram);
                if let Ok(protected) = peer.protect(datagram) {
                    let _ = connection.handle_datagram(0, &protected);
                }
                while connection.poll_transmit().is_some() {}
                while connection.poll_event().is_some() {}
            }
            _ => {
                drop(probe.unprotect_rtcp(datagram));
                if let Ok(protected) = rtcp_sender.protect(datagram) {
                    match receiver.unprotect_rtcp(&protected) {
                        Ok(unprotected) => {
                            assert_eq!(unprotected, datagram, "an SRTCP round trip changed the datagram");
                            assert!(
                                receiver.unprotect_rtcp(&protected).is_err(),
                                "the receiver accepted an SRTCP replay"
                            );
                        }
                        Err(SrtpFilterError::Srtp(SrtpError::TooManyStreams)) => {}
                        Err(error) => assert!(
                            !rtp::is_rtcp(datagram),
                            "the receiver refused an RTCP packet its SRTCP sender protected: {error}"
                        ),
                    }
                }
            }
        }
    }
}

/// Feeds hostile datagrams to the Nano connection, the side transport connection and the side stream reader, which
/// must neither panic nor stop answering.
pub fn rdpnano_connection(data: &[u8]) {
    use arbitrary::{Arbitrary as _, Unstructured};
    use ironrdp_rdpnano::connection::{ConnectionConfig, NanoConnection, Role};
    use ironrdp_rdpnano::side_connection::{SideTransportConfig, SideTransportConnection};
    use ironrdp_rdpnano::side_stream::SideStreamReader;

    #[derive(Debug, arbitrary::Arbitrary)]
    enum Step {
        /// A datagram for the Nano connection.
        Nano(Vec<u8>),
        /// A link packet for the side transport.
        Side(Vec<u8>),
        /// A payload for the side stream reader.
        Stream(Vec<u8>),
        /// Move the clock forward and let timers fire.
        Advance(u16),
    }

    let mut unstructured = Unstructured::new(data);
    let Ok(role) = bool::arbitrary(&mut unstructured) else {
        return;
    };
    let role = if role { Role::Client } else { Role::Server };
    let mut now_ms = 0u64;
    let mut nano = NanoConnection::new(ConnectionConfig::new(role, 1));
    if role == Role::Client {
        let _ = nano.connect(now_ms);
    }
    let mut side = SideTransportConnection::new(SideTransportConfig::client([0; 32], [0; 16], 1), now_ms);
    let _ = side.start(now_ms);
    let mut stream = SideStreamReader::new(true);

    let Ok(steps) = Vec::<Step>::arbitrary(&mut unstructured) else {
        return;
    };
    for step in steps {
        match step {
            Step::Nano(datagram) => drop(nano.handle_datagram(now_ms, &datagram)),
            Step::Side(packet) => drop(side.handle_link_packet(now_ms, &packet)),
            Step::Stream(payload) => {
                let _ = stream.push(&payload);
                while stream.read().is_some() {}
            }
            Step::Advance(ms) => {
                now_ms += u64::from(ms);
                let _ = nano.handle_timeout(now_ms);
                let _ = side.handle_timeout(now_ms);
            }
        }
        while nano.poll_transmit().is_some() {}
        while nano.poll_event().is_some() {}
        while let Ok(Some(_)) = side.poll_transmit(now_ms) {}
        while side.poll_event().is_some() {}
        while side.read().is_some() {}
    }
}

/// Feeds the ICE parsers of `ironrdp-rdpnano-tokio` text a session host or the orchestration service supplies.
///
/// The first byte picks the parser: the JSON session description of an ICE info PDU, an SDP candidate attribute, or
/// the orchestration's `iceServersConfig`.
/// What the session description and candidate parsers accept must write out again into text they accept, and whose
/// second reading writes out the same text: the writers normalize, so the first reading may differ from the second.
pub fn rdpnano_ice_parse(data: &[u8]) {
    use ironrdp_rdpnano_tokio::ice::{IceCandidate, IceSessionDescription, parse_ice_servers};

    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    match selector % 3 {
        0 => {
            let Ok(description) = IceSessionDescription::from_json(rest) else {
                return;
            };
            let written = description.to_json();
            let reread =
                IceSessionDescription::from_json(&written).expect("the written session description reads back");
            assert_eq!(reread.to_json(), written, "the written session description is stable");
            let _ = description.to_sdp_candidates();
        }
        1 => {
            let Ok(attribute) = core::str::from_utf8(rest) else {
                return;
            };
            let Some(candidate) = IceCandidate::from_sdp(attribute) else {
                return;
            };
            let written = candidate.to_sdp().expect("a candidate read from SDP writes SDP");
            let reread = IceCandidate::from_sdp(&written).expect("the written candidate reads back");
            assert_eq!(
                reread.to_sdp().as_deref(),
                Some(written.as_str()),
                "the written candidate is stable"
            );
        }
        _ => {
            let Ok(config) = serde_json::from_slice::<serde_json::Value>(rest) else {
                return;
            };
            for server in parse_ice_servers(&config) {
                assert!(!server.address.is_empty(), "a kept ICE server has an address");
                let _ = server.url();
            }
        }
    }
}

/// Feeds DirectStream graphics PDUs to the decoder and to the DsGfx client, which must neither panic nor stop
/// answering.
///
/// Each PDU the decoder accepts must encode, and the encoded bytes must decode into the same PDU.
pub fn directstream_dsgfx(data: &[u8]) {
    use arbitrary::{Arbitrary as _, Unstructured};
    use ironrdp_directstream::dsgfx::client::{DsGfxClient, DsGfxHandler, NegotiatedCapabilities, TargetRect};
    use ironrdp_directstream::dsgfx::pdu::{DsGfxPdu, Size, StreamCreatePdu, StreamId};
    use ironrdp_dvc::DvcProcessor as _;

    #[derive(Debug, arbitrary::Arbitrary)]
    enum Step {
        /// A payload the server sends on the channel.
        Pdu(Vec<u8>),
        /// A media channel DirectStream reports available.
        MediaChannel(Vec<u8>),
        /// The channel closes, and opens again.
        Reopen,
    }

    struct Ignore;

    impl DsGfxHandler for Ignore {
        fn capabilities_confirmed(&mut self, _: &NegotiatedCapabilities) {}
        fn stream_announced(&mut self, _: &StreamCreatePdu) {}
        fn present_stream(&mut self, _: StreamId, _: &[u8], _: TargetRect) {}
        fn move_stream(&mut self, _: StreamId, _: TargetRect) {}
        fn start_stream(&mut self, _: StreamId) {}
        fn stop_stream(&mut self, _: StreamId) {}
        fn destroy_stream(&mut self, _: StreamId) {}
        fn resize_output(&mut self, _: Size) {}
    }

    let mut client = DsGfxClient::new(Box::new(Ignore));
    let _ = client.start(1);
    let Ok(steps) = Vec::<Step>::arbitrary(&mut Unstructured::new(data)) else {
        return;
    };
    for step in steps {
        match step {
            Step::Pdu(payload) => {
                if let Ok(pdu) = ironrdp_core::decode::<DsGfxPdu>(&payload) {
                    let encoded = ironrdp_core::encode_vec(&pdu).expect("a decoded DsGfx PDU encodes");
                    let again = ironrdp_core::decode::<DsGfxPdu>(&encoded).expect("an encoded DsGfx PDU decodes");
                    assert_eq!(pdu, again, "a DsGfx PDU round trip changed the value");
                }
                client
                    .process(1, &payload)
                    .expect("the DsGfx client ignores malformed PDUs");
            }
            Step::MediaChannel(name) => client.media_channel_available(&name),
            Step::Reopen => {
                client.close(1);
                let _ = client.start(1);
            }
        }
    }
}

/// Feeds the DirectStream signalling parsers text the orchestration service, the calling service, or the session host's
/// SDP answer supplies.
///
/// The first byte picks the parser.
/// What the Trouter frame and SDP fingerprint parsers accept must write out into text they read back as the same value.
pub fn directstream_signaling_parse(data: &[u8]) {
    use ironrdp_directstream::ngc;
    use ironrdp_directstream::orchestration::{self, ClientSettings, ServerCapabilities};
    use ironrdp_directstream::pin::{CertificatePin, Fingerprint};
    use ironrdp_directstream::sdp::{DataAnswer, DataProtocol, DataProtocols, IceCandidate, SessionDescription};
    use ironrdp_directstream::trouter::{
        ConnectionInfo, DEFAULT_CONNECT_URL, Frame, Reconnect, ReconnectTarget, TrouterRequest,
    };

    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    let Ok(text) = core::str::from_utf8(rest) else {
        return;
    };
    match selector % 6 {
        0 => {
            let Ok(Some(server)) = ServerCapabilities::from_protocol_config_response_str(text) else {
                return;
            };
            let _ = server.skip_legacy_protocol_version();
            for pinning_requested in [false, true] {
                let _ = orchestration::negotiate(&server, &ClientSettings::default(), pinning_requested);
            }
        }
        1 => {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                let _ = ClientSettings::from_json(&value);
                if let Ok(info) = ConnectionInfo::from_json(&value) {
                    // oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
                    // A reconnection goes to the reconnect URL or the connect URL, which keeps its query until
                    // `QUERY_FAILURES` quick failures in a row and loses it from then on.
                    let mut reconnect = Reconnect::default();
                    let full = reconnect.url(DEFAULT_CONNECT_URL, &info, 0);
                    assert!(full == info.reconnect_url || full == DEFAULT_CONNECT_URL);
                    // A client with no previous connection, such as one a `trouter.reconnect` event started, applies the
                    // same query rule to the URL it was given.
                    let given = info.reconnect_url.as_str();
                    for failures in 0..=Reconnect::QUERY_FAILURES {
                        let url = reconnect.url(DEFAULT_CONNECT_URL, &info, 0);
                        let fresh = reconnect.fresh_url(given);
                        if failures < Reconnect::QUERY_FAILURES {
                            assert_eq!(url, full);
                            assert_eq!(fresh, given);
                        } else {
                            assert_eq!(Some(url), full.split('?').next());
                            assert_eq!(Some(fresh), given.split('?').next());
                        }
                        let _ = reconnect.next_delay(core::time::Duration::ZERO, 0);
                    }
                }
                if let Some(answer) = ngc::find_sdp_answer(&value) {
                    let _ = DataAnswer::from_sdp(answer);
                }
                if let serde_json::Value::Array(args) = &value {
                    let _ = ReconnectTarget::from_event_args(args);
                }
                let _ = ReconnectTarget::from_event_args(core::slice::from_ref(&value));
            }
            let _ = TrouterRequest::from_json(text);
            let _ = ngc::callback_name(text, "call");
            let call_end = ngc::CallEnd::from_body(text);
            let _ = (call_end.result_code(), call_end.name());
            let _ = ngc::CallEnd::from_callback(text, "call", text);
            let conversation_end = ngc::CallEnd::from_conversation_end_body(text);
            let _ = (conversation_end.result_code(), conversation_end.name());
            let _ = ngc::CallEnd::from_callback(
                &ngc::conversation_link_path("call", ngc::CONVERSATION_END_CALLBACK),
                "call",
                text,
            );
        }
        2 => {
            let Ok(frame) = Frame::parse(text) else {
                return;
            };
            let _ = frame.as_event();
            let reread = Frame::parse(&frame.encode()).expect("a written Trouter frame reads back");
            assert_eq!(reread, frame, "a Trouter frame round trip changed the value");
        }
        3 => {
            let _ = SessionDescription::parse(text);
            if let Ok(answer) = DataAnswer::from_sdp(text) {
                for offered in [DataProtocols::SCTP, DataProtocols::RTP, DataProtocols::BOTH] {
                    let _ = answer.selected_protocol(offered, DataProtocol::Sctp);
                }
            }
        }
        4 => {
            let _ = DataProtocols::parse(text);
            if let Some(candidate) = IceCandidate::parse(text) {
                let _ = candidate.to_attribute_value();
            }
            if let Some(fingerprint) = Fingerprint::from_sdp_value(text) {
                let reread = Fingerprint::from_sdp_value(&fingerprint.to_sdp_value())
                    .expect("a written SDP fingerprint reads back");
                assert_eq!(
                    reread.as_bytes(),
                    fingerprint.as_bytes(),
                    "an SDP fingerprint round trip changed the value"
                );
            }
        }
        _ => {
            if let Ok(pin) = CertificatePin::from_base64(text) {
                let _ = pin.verify(rest);
                let _ = pin.fingerprint();
            }
        }
    }
}

/// Feeds the DirectStream media parsers datagrams a peer supplies: SRTP and SRTCP, the video's RTP and H.264
/// payloads, and the RTP data mode's data packets, NACKs and retransmissions.
///
/// They must not panic, what an SRTP sender protects its receiver must unprotect into the same packet, and the H.264
/// depacketizer must hold at most one access unit's budget.
pub fn directstream_media(data: &[u8]) {
    use arbitrary::{Arbitrary as _, Unstructured};
    use core::time::Duration;
    use ironrdp_directstream::rtp::{H264Depacketizer, MAX_ACCESS_UNIT, RtpPacket};
    use ironrdp_directstream::srtp::{DtlsSide, SrtcpReceiver, SrtpProfile, SrtpReceiver, SrtpSender};
    use ironrdp_directstream::xdata::{
        DataDepacketizer, DataPacketHeader, GenericNack, ReceiverConfig, RtpDataReceiver, RtpDataSender, SenderConfig,
        rtcp_packets,
    };
    use std::time::Instant;

    #[derive(Debug, arbitrary::Arbitrary)]
    enum Step {
        /// An SRTP packet, and the same bytes as an RTP packet to protect and unprotect again.
        Srtp(bool, Vec<u8>),
        /// An SRTCP packet.
        Srtcp(bool, Vec<u8>),
        /// An RTP packet of the video media channel.
        Video(Vec<u8>),
        /// An RTP packet of the data channel in RTP mode.
        Data(Vec<u8>),
        /// An RTCP compound packet for the data channel's sender.
        Rtcp(Vec<u8>),
        /// A data packet for the depacketizer alone.
        DataPacket(Vec<u8>),
        /// Move the clock forward and let timers fire.
        Advance(u16),
    }

    let material: Vec<u8> = (0..=u8::MAX).collect();
    let profile = |gcm: bool| {
        if gcm {
            SrtpProfile::AeadAes256Gcm
        } else {
            SrtpProfile::Aes128CmHmacSha1_80
        }
    };
    let mut now = Instant::now();
    // Receivers that keep their sources across steps, up to their bound.
    let mut srtp_receivers = [false, true].map(|gcm| {
        SrtpReceiver::with_profile(
            profile(gcm),
            &material[..profile(gcm).keying_material_len()],
            DtlsSide::Client,
        )
        .expect("SRTP keys")
    });
    let mut depacketizer = H264Depacketizer::new();
    let mut data_depacketizer = DataDepacketizer::new();
    let mut receiver = RtpDataReceiver::new(ReceiverConfig::new(1));
    let Ok(mut sender) = RtpDataSender::new(SenderConfig {
        ssrc: 2,
        rtx_ssrc: 3,
        data_id: 1,
        initial_sequence: 0,
        initial_rtx_sequence: 0,
        history: 64,
    }) else {
        return;
    };
    let _ = sender.send(&[0; 4096], 0);

    let Ok(steps) = Vec::<Step>::arbitrary(&mut Unstructured::new(data)) else {
        return;
    };
    for step in steps {
        match step {
            Step::Srtp(gcm, packet) => {
                let profile = profile(gcm);
                let material = &material[..profile.keying_material_len()];
                let receiver = || SrtpReceiver::with_profile(profile, material, DtlsSide::Client).expect("SRTP keys");
                let persistent = &mut srtp_receivers[usize::from(gcm)];
                let _ = receiver().unprotect(&packet);
                let _ = persistent.unprotect(&packet);
                let mut sender = SrtpSender::with_profile(profile, material, DtlsSide::Server).expect("SRTP keys");
                if let Ok(protected) = sender.protect(&packet) {
                    let _ = persistent.unprotect(&protected);
                    let unprotected = receiver()
                        .unprotect(&protected)
                        .expect("an SRTP packet the peer protected unprotects");
                    assert_eq!(unprotected, packet, "an SRTP round trip changed the packet");
                }
            }
            Step::Srtcp(gcm, packet) => {
                let profile = profile(gcm);
                let material = &material[..profile.keying_material_len()];
                let mut receiver =
                    SrtcpReceiver::with_profile(profile, material, DtlsSide::Client).expect("SRTCP keys");
                let _ = receiver.unprotect(&packet);
            }
            Step::Video(packet) => {
                if let Some(packet) = RtpPacket::parse(&packet) {
                    let _ = depacketizer.push(&packet);
                    assert!(
                        depacketizer.buffered_len() <= MAX_ACCESS_UNIT,
                        "the H.264 depacketizer exceeded its budget"
                    );
                }
            }
            Step::Data(packet) => {
                if let Ok((header, _)) = DataPacketHeader::decode(&packet) {
                    let _ = header.len();
                }
                if receiver.receive(&packet, now).is_err() {
                    receiver = RtpDataReceiver::new(ReceiverConfig::new(1));
                }
            }
            Step::Rtcp(compound) => {
                for packet in rtcp_packets(&compound) {
                    let _ = GenericNack::decode(packet);
                }
                let _ = sender.handle_rtcp(&compound);
                let _ = sender.probe_tail();
            }
            Step::DataPacket(packet) => {
                if data_depacketizer.push(&packet).is_err() {
                    data_depacketizer = DataDepacketizer::new();
                }
            }
            Step::Advance(ms) => {
                now += Duration::from_millis(u64::from(ms));
                if receiver.handle_timeout(now).is_err() {
                    receiver = RtpDataReceiver::new(ReceiverConfig::new(1));
                }
            }
        }
    }
}

/// Feeds the SRTP and SRTCP receivers of every profile packets a peer supplies, and protects the same bytes as an RTP
/// or RTCP packet to unprotect them again.
///
/// The input is a sequence of records: a selector byte, a big-endian 16-bit length, and that many packet bytes (fewer
/// when the input ends first).
/// The selector modulo 6 picks the profile (modulo 3) and SRTP or SRTCP.
/// An SRTP record also goes through the packet transform of the profile, with the encrypted part starting at the
/// selector's high nibble and the packet index, IV SSRC and authenticated rollover counter read from the packet's first
/// 12 bytes.
///
/// Nothing may panic, a fresh receiver must unprotect what a fresh sender protected into the same packet, and what a
/// receiver keyed for the peer accepts must be what the peer's sender protected.
/// The packet transform must unprotect what it protected with the same parameters, and AES-CM must refuse it under
/// another authenticated rollover counter.
pub fn srtp(data: &[u8]) {
    use ironrdp_srtp::{
        DtlsSide, SrtcpReceiver, SrtcpSender, SrtpError, SrtpPacketCipher, SrtpProfile, SrtpReceiver, SrtpSender,
    };

    const PROFILES: [SrtpProfile; 3] = [
        SrtpProfile::Aes128CmHmacSha1_80,
        SrtpProfile::AeadAes128Gcm,
        SrtpProfile::AeadAes256Gcm,
    ];

    let material: Vec<u8> = (0..=u8::MAX).collect();
    let material = |profile: SrtpProfile| &material[..profile.keying_material_len()];
    let media_pair = |profile: SrtpProfile| {
        (
            SrtpSender::with_profile(profile, material(profile), DtlsSide::Server).expect("SRTP keys"),
            SrtpReceiver::with_profile(profile, material(profile), DtlsSide::Client).expect("SRTP keys"),
        )
    };
    let control_pair = |profile: SrtpProfile| {
        (
            SrtcpSender::with_profile(profile, material(profile), DtlsSide::Server).expect("SRTCP keys"),
            SrtcpReceiver::with_profile(profile, material(profile), DtlsSide::Client).expect("SRTCP keys"),
        )
    };
    // Contexts that keep their sources, rollover counters and replay windows across records.
    let mut media_contexts = PROFILES.map(media_pair);
    let mut control_contexts = PROFILES.map(control_pair);
    let ciphers = PROFILES.map(|profile| {
        let material = material(profile);
        let salt = &material[2 * profile.master_key_len()..][..profile.master_salt_len()];
        SrtpPacketCipher::with_master_key(profile, &material[..profile.master_key_len()], salt).expect("SRTP keys")
    });

    let mut rest = data;
    while let [selector, high, low, tail @ ..] = rest {
        let len = usize::from(u16::from_be_bytes([*high, *low])).min(tail.len());
        let (packet, tail) = tail.split_at(len);
        rest = tail;
        let index = usize::from(*selector % 3);
        let profile = PROFILES[index];

        if *selector % 6 < 3 {
            let (sender, receiver) = &mut media_contexts[index];
            let _ = receiver.unprotect(packet);
            if let Ok(protected) = sender.protect(packet) {
                if let Ok(unprotected) = receiver.unprotect(&protected) {
                    assert_eq!(
                        unprotected, packet,
                        "an SRTP receiver accepted another packet than was sent"
                    );
                }
            }
            let (mut sender, mut receiver) = media_pair(profile);
            if let Ok(protected) = sender.protect(packet) {
                let unprotected = receiver
                    .unprotect(&protected)
                    .expect("an SRTP packet the peer protected unprotects");
                assert_eq!(unprotected, packet, "an SRTP round trip changed the packet");
            }

            let cipher = &ciphers[index];
            let word = |at: usize| {
                packet
                    .get(at..at + 4)
                    .map_or(0, |bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            };
            let encrypt_from = usize::from(*selector >> 4).min(packet.len());
            let packet_index = ((u64::from(word(0)) << 16) | u64::from(word(4) >> 16)) & ((1 << 48) - 1);
            let (ssrc, auth_roc) = (word(8), word(4));
            let _ = cipher.unprotect(packet, encrypt_from, ssrc, packet_index, auth_roc);
            let protected = cipher
                .protect(packet, encrypt_from, ssrc, packet_index, auth_roc)
                .expect("an index below 2^48 and a packet as long as its clear part protect");
            assert_eq!(protected.len(), packet.len() + cipher.tag_len());
            assert_eq!(
                cipher.unprotect(&protected, encrypt_from, ssrc, packet_index, auth_roc),
                Ok(packet.to_vec()),
                "an SRTP packet transform round trip changed the packet"
            );
            if profile == SrtpProfile::Aes128CmHmacSha1_80 {
                assert_eq!(
                    cipher.unprotect(&protected, encrypt_from, ssrc, packet_index, !auth_roc),
                    Err(SrtpError::Authentication),
                    "the HMAC-SHA1 tag ignored the authenticated rollover counter"
                );
            }
        } else {
            let (sender, receiver) = &mut control_contexts[index];
            let _ = receiver.unprotect(packet);
            if let Ok(protected) = sender.protect(packet) {
                if let Ok(unprotected) = receiver.unprotect(&protected) {
                    assert_eq!(
                        unprotected, packet,
                        "an SRTCP receiver accepted another packet than was sent"
                    );
                }
            }
            let (mut sender, mut receiver) = control_pair(profile);
            if let Ok(protected) = sender.protect(packet) {
                let unprotected = receiver
                    .unprotect(&protected)
                    .expect("an SRTCP packet the peer protected unprotects");
                assert_eq!(unprotected, packet, "an SRTCP round trip changed the packet");
            }
        }
    }
}

/// Decodes MS-RDPEWA messages from untrusted bytes: a request as the client does, and a `GET_CREDENTIALS` response as
/// the server does, checking that a credential list that decodes survives an encode and decode unchanged.
pub fn rdpewa_credentials(data: &[u8]) {
    use ironrdp_rdpewa::{CredentialMetadata, RdpewaRequest, RdpewaResponse};

    let _ = RdpewaRequest::decode(data);
    if let Ok(response) = RdpewaResponse::decode(data) {
        let _ = CredentialMetadata::decode_list(&response.payload);
    }
    if let Ok(credentials) = CredentialMetadata::decode_list(data) {
        let payload = CredentialMetadata::encode_list(&credentials).expect("a decoded credential list encodes");
        assert_eq!(
            CredentialMetadata::decode_list(&payload).expect("an encoded credential list decodes"),
            credentials
        );
    }
}

/// Feeds arbitrary server certificates and frames to the Standard RDP Security entry points.
///
/// The input first exercises certificate encryption and every framing entry point directly from offset 0.
/// It then runs `[selector, len_hi, len_lo, bytes..]` records against fresh and persistent contexts across all valid encryption methods and levels.
/// Nothing may panic, accepted frames must remain decodable with bounded bandwidth counts, and a MAC mismatch must invalidate every clone.
pub fn rdpsec(data: &[u8]) {
    use ironrdp_core::{ReadCursor, decode_cursor};
    use ironrdp_pdu::Action;
    use ironrdp_pdu::fast_path::FastPathHeader;
    use ironrdp_pdu::gcc::{EncryptionLevel, EncryptionMethod};
    use ironrdp_pdu::mcs::McsMessage;
    use ironrdp_pdu::x224::X224;
    use ironrdp_rdpsec::{SecurityError, SharedSecurity, encrypt_client_random};

    const CLIENT_RANDOM: [u8; 32] = [0x11; 32];
    const SERVER_RANDOM: [u8; 32] = [0x22; 32];
    const IO_CHANNEL: u16 = 1003;
    const MSG_CHANNEL: u16 = 1005;
    const CONFIGS: [(EncryptionMethod, EncryptionLevel); 7] = [
        (EncryptionMethod::BIT_40, EncryptionLevel::Low),
        (EncryptionMethod::BIT_40, EncryptionLevel::ClientCompatible),
        (EncryptionMethod::BIT_56, EncryptionLevel::Low),
        (EncryptionMethod::BIT_56, EncryptionLevel::ClientCompatible),
        (EncryptionMethod::BIT_128, EncryptionLevel::Low),
        (EncryptionMethod::BIT_128, EncryptionLevel::ClientCompatible),
        (EncryptionMethod::BIT_128, EncryptionLevel::High),
    ];

    let new_security = |(method, level): (EncryptionMethod, EncryptionLevel)| {
        SharedSecurity::new(&CLIENT_RANDOM, &SERVER_RANDOM, method, level).expect("valid RDP security config")
    };

    let check_decrypt = |security: &SharedSecurity,
                         action: Action,
                         packet: &[u8],
                         msg_channel: Option<u16>,
                         license_channel: Option<u16>|
     -> bool {
        let clone = security.clone();
        match security.decrypt_frame(action, packet, msg_channel, license_channel) {
            Ok((plain, byte_count)) => {
                assert!(
                    byte_count <= plain.len(),
                    "bandwidth byte count {byte_count} exceeded reconstructed frame length {}",
                    plain.len()
                );
                let mut src = ReadCursor::new(&plain);
                match action {
                    Action::FastPath => {
                        let header = decode_cursor::<FastPathHeader>(&mut src)
                            .expect("decrypted fast-path frame has a valid header");
                        assert!(
                            header.flags.is_empty(),
                            "decrypted fast-path frame retains encryption flags: {:?}",
                            header.flags
                        );
                        assert_eq!(
                            header.data_length,
                            src.remaining().len(),
                            "decrypted fast-path frame length matches remaining payload"
                        );
                    }
                    Action::X224 => {
                        let _ = decode_cursor::<X224<McsMessage<'_>>>(&mut src)
                            .expect("decrypted X.224 frame decodes as an MCS message");
                    }
                }
                true
            }
            Err(SecurityError::InvalidMac) => {
                assert_eq!(
                    clone.decrypt_frame(action, packet, msg_channel, license_channel),
                    Err(SecurityError::InvalidState),
                    "MAC failure must invalidate every handle to the stream"
                );
                false
            }
            Err(SecurityError::InvalidState) => false,
            Err(_) => true,
        }
    };

    let check_encrypt = |security: &SharedSecurity, packet: &[u8]| -> bool {
        match security.encrypt_frame(packet, IO_CHANNEL, Some(MSG_CHANNEL)) {
            Ok(encrypted) => {
                assert_eq!(
                    packet.is_empty(),
                    encrypted.is_empty(),
                    "encrypt_frame emptiness must match input emptiness"
                );
                true
            }
            Err(SecurityError::InvalidState) => false,
            Err(_) => security.encrypt_frame(&[], IO_CHANNEL, Some(MSG_CHANNEL)).is_ok(),
        }
    };

    // Exercise raw attacker bytes directly from offset 0 for certificates and single frames.
    let _ = encrypt_client_random(data, &CLIENT_RANDOM);
    for config in [
        (EncryptionMethod::BIT_128, EncryptionLevel::ClientCompatible),
        (EncryptionMethod::BIT_40, EncryptionLevel::Low),
    ] {
        let _ = check_decrypt(&new_security(config), Action::FastPath, data, None, None);
        let _ = check_decrypt(
            &new_security(config),
            Action::X224,
            data,
            Some(MSG_CHANNEL),
            Some(IO_CHANNEL),
        );
    }
    let _ = check_encrypt(
        &new_security((EncryptionMethod::BIT_128, EncryptionLevel::ClientCompatible)),
        data,
    );
    let _ = new_security((EncryptionMethod::BIT_128, EncryptionLevel::ClientCompatible)).encrypt_with_header(data);
    let _ = new_security((EncryptionMethod::BIT_128, EncryptionLevel::ClientCompatible)).encrypt_confirm_active(
        data,
        IO_CHANNEL,
        data.first().is_some_and(|byte| byte & 1 != 0),
    );

    // Exercise stateful sequences across all valid method and level pairs.
    let mut contexts = CONFIGS.map(new_security);
    let mut rest = data;
    while let [selector, high, low, tail @ ..] = rest {
        let len = usize::from(u16::from_be_bytes([*high, *low])).min(tail.len());
        let (packet, tail) = tail.split_at(len);
        rest = tail;

        let index = usize::from(*selector) % CONFIGS.len();
        let config = CONFIGS[index];
        let op = (usize::from(*selector) / CONFIGS.len()) % 6;

        match op {
            0 => {
                let _ = check_decrypt(&new_security(config), Action::FastPath, packet, None, None);
                if !check_decrypt(&contexts[index], Action::FastPath, packet, None, None) {
                    contexts[index] = new_security(config);
                }
            }
            1 => {
                let _ = check_decrypt(
                    &new_security(config),
                    Action::X224,
                    packet,
                    Some(MSG_CHANNEL),
                    Some(IO_CHANNEL),
                );
                if !check_decrypt(
                    &contexts[index],
                    Action::X224,
                    packet,
                    Some(MSG_CHANNEL),
                    Some(IO_CHANNEL),
                ) {
                    contexts[index] = new_security(config);
                }
            }
            2 => {
                let _ = check_decrypt(&new_security(config), Action::X224, packet, None, None);
            }
            3 => {
                let _ = check_encrypt(&new_security(config), packet);
                if !check_encrypt(&contexts[index], packet) {
                    contexts[index] = new_security(config);
                }
            }
            4 => {
                let _ = new_security(config).encrypt_with_header(packet);
                let _ = contexts[index].encrypt_with_header(packet);
            }
            _ => {
                let _ = encrypt_client_random(packet, &CLIENT_RANDOM);
                let _ = contexts[index].encrypt_confirm_active(packet, IO_CHANNEL, *selector & 0x80 != 0);
            }
        }
    }
}
