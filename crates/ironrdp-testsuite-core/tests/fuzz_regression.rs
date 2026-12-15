macro_rules! check {
    ($oracle:ident) => {{
        use ironrdp_fuzzing::oracles;

        const REGRESSION_DATA_FOLDER: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            concat!("/test_data/fuzz_regression/", stringify!($oracle))
        );

        println!("Read directory {REGRESSION_DATA_FOLDER}");
        for entry in std::fs::read_dir(REGRESSION_DATA_FOLDER).unwrap() {
            let entry = entry.unwrap();
            println!("Check {}", entry.path().display());
            let test_case = std::fs::read(entry.path()).unwrap();
            oracles::$oracle(&test_case);
        }
    }};
}

#[test]
fn check_pdu_decode() {
    check!(pdu_decode);
}

#[test]
fn check_cliprdr_format() {
    check!(cliprdr_format);
}

#[test]
fn check_bulk_decompress_mppc() {
    check!(bulk_decompress_mppc);
}

#[test]
fn check_bulk_decompress_ncrush() {
    check!(bulk_decompress_ncrush);
}

#[test]
fn check_bulk_decompress_xcrush() {
    check!(bulk_decompress_xcrush);
}

#[test]
fn check_bulk_decompress_rdp8() {
    check!(bulk_decompress_rdp8);
}

#[test]
fn check_bulk_round_trip() {
    check!(bulk_round_trip);
}

#[test]
fn check_pdu_round_trip() {
    check!(pdu_round_trip);
}

#[test]
fn check_channel_process() {
    check!(channel_process);
}

// `seed-printer-properties-dialog.bin` walks the dialog path: INIT_PRINTER_REQ, an asynchronous printer properties
// request with callback interface 1, then the server's response on that interface, which the client releases.
#[test]
fn check_rdpexps_channel_process() {
    check!(rdpexps_channel_process);
}

#[test]
fn check_egfx_round_trip() {
    check!(egfx_round_trip);
}

#[test]
fn check_egfx_avc420_decode() {
    check!(egfx_avc420_decode);
}

#[test]
fn check_egfx_annex_b() {
    check!(egfx_annex_b);
}

#[test]
fn check_egfx_multi_frame() {
    check!(egfx_multi_frame);
}

#[test]
fn check_rdpeusb_decode() {
    check!(rdpeusb_decode);
}

#[test]
fn check_message_decoding_invariants() {
    check!(message_decoding_invariants);
}

#[test]
fn check_egfx_avc444_decode() {
    check!(egfx_avc444_decode);
}

#[test]
fn check_egfx_zgfx_decompress() {
    check!(egfx_zgfx_decompress);
}

#[test]
fn check_egfx_surface_state() {
    check!(egfx_surface_state);
}

// oracle: spec crates/ironrdp-fuzzing/src/oracles/mod.rs §nscodec_decode (no panic, four bytes per pixel on success; hand-built coverage seeds for a raw 2x2 stream and a subsampled 3x3 stream, not crash reproductions)
#[test]
fn check_nscodec_decode() {
    check!(nscodec_decode);
}

// The seed is a hand-built message packing a Filter-Updated and an Application-Removed order, not a crash reproduction.
// oracle: property round-trip (every decoded order encodes and decodes back to an equal order); property (decoding
// never panics)
#[test]
fn check_encomsp_decode() {
    check!(encomsp_decode);
}

// The seed is a hand-built first-type invitation, not a crash reproduction.
// oracle: property (decoding, invitation parsing, expert blob parsing and PassStub decryption never panic)
#[test]
fn check_remdesk_decode() {
    check!(remdesk_decode);
}

// oracle: spec crates/ironrdp-fuzzing/src/oracles/mod.rs §rdpsnd_codec_decode (no panic for any accepted format; seeds built from the FFmpeg vectors in crates/ironrdp-testsuite-core/test_data/audio)
#[test]
fn check_rdpsnd_codec_decode() {
    check!(rdpsnd_codec_decode);
}

// The seeds are hand-built Orders updates holding an OpaqueRect and a Switch Surface order, not crash reproductions.
// The check is that decoding an update twice with one decoder never panics.
// oracle: spec MS-RDPEGDI §2.2.2.1 and §2.2.2.2 (the slow-path and fast-path Orders update framing the seeds use)
#[test]
fn check_drawing_orders_decode() {
    check!(drawing_orders_decode);
}

#[test]
fn rdpear_ndr_oracle_accepts_all_four_surfaces_and_bounded_mutations() {
    use ironrdp_fuzzing::oracles::rdpear_ndr_round_trip;
    use ironrdp_rdpear::ndr::{
        CompareCredentialsResponse, Endianness, KerberosRequest, KerberosResponse, KerberosResponseCall,
        KeyAgreementRequest, NdrLimits, NdrProfile, NegotiateVersion, NtlmRequest, NtlmResponse, NtlmResponseCall,
        OutputBuffer,
    };

    for endian in [Endianness::Little, Endianness::Big] {
        for profile in [NdrProfile::Published, NdrProfile::WindowsNative] {
            let inputs = [
                KerberosRequest::DestroyKeyAgreement(KeyAgreementRequest {
                    key_agreement_handle: i64::MIN,
                })
                .encode_with_profile(endian, NdrLimits::default(), profile)
                .expect("valid Kerberos request"),
                KerberosResponse {
                    status: -123,
                    call: KerberosResponseCall::HashS4UPreauth(OutputBuffer {
                        length: Some(3),
                        value: Some(Some(vec![1, 2, 3])),
                    }),
                }
                .encode_with_profile(endian, NdrLimits::default(), profile)
                .expect("valid Kerberos response"),
                NtlmRequest::NegotiateVersion(NegotiateVersion { version: 0x1234_5678 })
                    .encode_with_profile(endian, NdrLimits::default(), profile)
                    .expect("valid NTLM request"),
                NtlmResponse {
                    status: i32::MIN,
                    call: NtlmResponseCall::CompareCredentials(CompareCredentialsResponse {
                        are_nt_owfs_equal: -1,
                        are_lm_owfs_equal: 1,
                        are_sha_owfs_equal: 0,
                    }),
                }
                .encode_with_profile(endian, NdrLimits::default(), profile)
                .expect("valid NTLM response"),
            ];
            for input in inputs {
                rdpear_ndr_round_trip(&input);
                for length in 0..input.len() {
                    rdpear_ndr_round_trip(&input[..length]);
                }
                for offset in 0..input.len() {
                    let mut mutated = input.clone();
                    mutated[offset] ^= 0xff;
                    rdpear_ndr_round_trip(&mutated);
                }
            }
        }
    }
}
