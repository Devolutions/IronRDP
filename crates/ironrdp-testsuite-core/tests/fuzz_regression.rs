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

// `seed-renderer-initialization.bin` walks a video renderer's setup: SINK_INIT, the source's init, RPC_ACQUIRE_RENDERER,
// RPC_R_INITIALIZE for video only, then the H.264 stream's initialize callback split across two writes.
#[test]
fn check_mmr_channel_process() {
    check!(mmr_channel_process);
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

// oracle: regression crates/ironrdp-testsuite-core/test_data/fuzz_regression/directstream_media/srtp-first-sequence-zero, an SRTP packet with sequence number 0 that a fresh receiver failed to authenticate
#[test]
fn check_directstream_media() {
    check!(directstream_media);
}

// The seed is hand-built: SRTP packets with sequence numbers 0 and 1 and an SRTCP packet for each profile, not a crash
// reproduction.
// oracle: property round-trip (a fresh receiver unprotects what a fresh sender protected); spec RFC 3711 §3.3.1 (the
// first packet received is the reference, so a stream may start at sequence number 0)
#[test]
fn check_srtp() {
    check!(srtp);
}

// The seeds are hand-built, not crash reproductions.
// `seed-round-trips-and-handshake.bin` holds a round trip for each profile, the second one with sequence number 0xFFFF,
// a forged datagram between them, and a connection handshake request sent in the clear then protected.
// `seed-srtcp-receive.bin` drives the SRTCP receive path.
// oracle: property round-trip (a receiver restores, in order, every packet its sender protected, and refuses it the
// second time, on the SRTP and the SRTCP path); reference rdpnanoTransport.dll
// 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (the 64-packet replay window)
#[test]
fn check_rdpnano_srtp() {
    check!(rdpnano_srtp);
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

// oracle: mutant a Nano round-trip oracle that re-decodes the bare encoding, without the bytes the wire carries around it
#[test]
fn rdpnano_oracle_accepts_structures_the_wire_frames() {
    use ironrdp_fuzzing::oracles::rdpnano_pdu_round_trip;
    use ironrdp_rdpnano::conctrl::PDU_TYPE_CHANNEL_TRANSFER_REQUEST;
    use ironrdp_rdpnano::fec::{HEADER_SIZE, SYMBOL_SIZE};
    use ironrdp_rdpnano::signaling::{PDU_TYPE_ICE_INFO, SIGNALING_VERSION};

    // Selector 3: a channel transfer request without lists, padded to the 16 bytes a client requires.
    let mut transfer = vec![3];
    transfer.extend_from_slice(&PDU_TYPE_CHANNEL_TRANSFER_REQUEST.to_le_bytes());
    transfer.extend_from_slice(&[0, 0, 1, 0, 0, 0]);
    transfer.resize(1 + 16, 0);
    rdpnano_pdu_round_trip(&transfer);

    // Selector 9: an FEC symbol header (last symbol size 1, one source symbol) and its symbol.
    let mut symbol = vec![9, 1, 0, 0, 0, 1, 0, 0, 0];
    symbol.resize(1 + HEADER_SIZE + SYMBOL_SIZE, 0xA5);
    rdpnano_pdu_round_trip(&symbol);

    // Selector 18: an ICE info PDU without a message, which the decoder refuses.
    let mut ice_info = vec![18];
    ice_info.extend_from_slice(&PDU_TYPE_ICE_INFO.to_le_bytes());
    ice_info.extend_from_slice(&[0, 0, 1, 0, 0, 0]);
    ice_info.extend_from_slice(&SIGNALING_VERSION.to_le_bytes());
    ice_info.extend_from_slice(&[0, 0, 0xFF]);
    rdpnano_pdu_round_trip(&ice_info);
}

// oracle: mutant an ICE oracle that requires the first reading of a session description or candidate to equal the
// second, which the writers' normalization breaks
#[test]
fn rdpnano_ice_oracle_accepts_what_the_writers_normalize() {
    use ironrdp_fuzzing::oracles::rdpnano_ice_parse;

    // Selector 0: a host candidate whose tunnel transport repeats its transport and that names a relay standard, both of
    // which the writer leaves out.
    let mut description = vec![0];
    description.extend_from_slice(
        br#"{"Version": 1, "Username": "u", "Password": "p", "Candidates": {"count": 1, "0": {
            "transportAddress": "192.0.2.1:3390", "baseAddress": "192.0.2.1:3390", "type": 0, "priority": 7,
            "foundation": 1, "transport": "udp", "tunnelTransport": "udp", "relayStandard": 2}}}"#,
    );
    rdpnano_ice_parse(&description);

    // Selector 1: a host candidate with a related address, which the writer leaves out.
    let mut candidate = vec![1];
    candidate.extend_from_slice(b"candidate:1 1 udp 7 192.0.2.1 3390 typ host raddr 192.0.2.2 rport 3391");
    rdpnano_ice_parse(&candidate);

    // Selector 2: a TURN server without credentials, which the parser drops, and a STUN server.
    let mut servers = vec![2];
    servers.extend_from_slice(
        br#"{"turnServers": [{"url": {"host": "turn.example", "port": 3478}}],
            "stunServers": [{"url": {"host": "2001:db8::1", "port": 3478}}]}"#,
    );
    rdpnano_ice_parse(&servers);
}

// oracle: mutant no panic, dead keys typing nothing, and only held keys coming up, over the hand-built coverage seeds for French AltGr and dead keys and Swiss German lock keys and keypad
// oracle: regression crates/ironrdp-testsuite-core/test_data/fuzz_regression/keyboard_layout_events/e1_release_with_both_prefixes.bin (the CI crash of an E1 key released with both prefix flags)
#[test]
fn check_keyboard_layout_events() {
    check!(keyboard_layout_events);
}

// oracle: property round-trip, over the MS-RDPEWA 2.2.2.2 example response, bare and behind an S_OK HRESULT
#[test]
fn check_rdpewa_credentials() {
    check!(rdpewa_credentials);
}

// oracle: spec MS-RDPBCGR §5.3.4.1, §5.3.6 and §5.3.8
#[test]
fn rdpsec_oracle_handles_frames_certificates_and_mutations() {
    use ironrdp_fuzzing::oracles::rdpsec;

    let samples: [&[u8]; 6] = [
        &[],
        &[0x00, 0x02],
        &[0x03, 0, 0, 9, 0x02, 0xf0, 0x80, 0x21, 0x80],
        &[
            0x80, 0x0d, 0x47, 0x97, 0x3a, 0x18, 0x36, 0x02, 0xec, 0x18, 0x95, 0x4f, 0xb4,
        ],
        &[0x04, 0x09, 0x20, 0x00, 0x08, 0x0a, 0x00, 0x14, 0x00],
        &[0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
    ];

    let mut stream = Vec::new();
    for (index, sample) in samples.iter().enumerate() {
        rdpsec(sample);
        for op in 0u8..6 {
            let selector = op * 7 + u8::try_from(index % 7).expect("index fits in u8");
            stream.push(selector);
            stream.extend_from_slice(&u16::try_from(sample.len()).expect("sample fits in u16").to_be_bytes());
            stream.extend_from_slice(sample);
        }
        for cut in 0..sample.len() {
            rdpsec(&sample[..cut]);
        }
    }
    rdpsec(&stream);
}

#[test]
fn check_acceptor_state_machine() {
    check!(acceptor_state_machine);
}

// oracle: regression crates/ironrdp-testsuite-core/test_data/fuzz_regression/acceptor_state_machine/mouse_wheel_out_of_range.bin
// (a typed input frame whose mouse event carries a wheel rotation outside the range `MousePdu` can encode)
#[test]
fn acceptor_state_machine_mouse_wheel_out_of_range() {
    use ironrdp_fuzzing::oracles::{self, AcceptorPduKind};

    let outcome = oracles::acceptor_state_machine(include_bytes!(
        "../test_data/fuzz_regression/acceptor_state_machine/mouse_wheel_out_of_range.bin"
    ));

    // The input still has to reach the typed Slow-Path Input Event PDU it was minimized for, or it no longer guards the
    // crash.
    assert!(
        outcome.typed_frames.contains(&AcceptorPduKind::SlowPathInput),
        "the regression input no longer builds a typed Slow-Path Input Event PDU: {outcome:?}"
    );
}

// oracle: spec MS-RDPBCGR §1.3.1.1 (each seed passes a valid connection sequence from the state it names on, so the
// server accepts it)
// oracle: mutant seed whose replay length no longer stops at the state it is named for (the takeover check)
proptest::proptest! {
    #[test]
    fn acceptor_state_machine_accepts_every_seed(config in proptest::num::u16::ANY) {
        use ironrdp_fuzzing::oracles;

        for seed in oracles::acceptor_state_machine_seeds(config) {
            let outcome = oracles::acceptor_state_machine(&seed.bytes);
            proptest::prop_assert!(outcome.accepted, "{}", seed.name);
            proptest::prop_assert_eq!(outcome.takeover, seed.outcome.takeover, "{}", seed.name);
        }
    }
}

/// Acceptor configurations with every option off, two that cover every option between them, and every option on.
const ACCEPTOR_CONFIGS: [u16; 4] = [0x0000, 0x5abb, 0xa544, 0xffff];

// oracle: mutant acceptor that panics, or breaks one of the per-step checks of the oracle, on a well-formed client PDU
// of any kind (each check inside the oracle carries its own marker)
#[test]
#[expect(
    clippy::print_stdout,
    reason = "names the case an assertion inside the oracle fails on, as `check!` does"
)]
fn acceptor_state_machine_holds_for_typed_frames() {
    use ironrdp_fuzzing::oracles::{self, AcceptorFrameMode, AcceptorPduKind};

    for config in ACCEPTOR_CONFIGS {
        // The full-replay seed reads no fuzzer input, so only the takeover seeds can carry a typed frame.
        let seeds = oracles::acceptor_state_machine_seeds(config)
            .into_iter()
            .filter_map(|seed| Some((seed.outcome.takeover?, seed)));
        for (takeover, seed) in seeds {
            let (header, rest) = seed.bytes.split_at(3);
            let modes = [
                (
                    AcceptorFrameMode::TYPED | AcceptorFrameMode::ANY_KIND,
                    &AcceptorPduKind::ALL[..],
                ),
                (AcceptorFrameMode::TYPED, read_in(takeover.state, takeover.reactivation)),
            ];
            for (mode, expected) in modes {
                let input = |first: u8, second: u8| {
                    println!("Check {} in mode {mode}, typed frame {first}, {second}", seed.name);
                    let mut input = header.to_vec();
                    input.extend([mode, 4, 0, first, second, 0, 0]);
                    input.extend(rest);
                    input
                };

                // Chunks starting with every byte value cover every client PDU type a typed frame can carry, and a
                // second byte of 0 makes most frames carry the values the server expects.
                let kinds: Vec<_> = (u8::MIN..=u8::MAX)
                    .flat_map(|first| oracles::acceptor_state_machine(&input(first, 0)).typed_frames)
                    .collect();
                // oracle: spec MS-RDPBCGR §1.3.1.1 and §1.3.1.3 (the client PDUs the takeover state reads, apart from
                // the Initiate Multitransport Response during finalization)
                // oracle: mutant PDU table that no longer offers the Initiate Multitransport Response during
                // finalization, which the acceptor tolerates there and MS-RDPBCGR §3.2.5.15.1 leaves open
                // oracle: mutant typed frame builder that never yields a PDU of some kind, or reads the kind from a
                // byte other than the first
                for kind in expected {
                    assert!(
                        kinds.contains(kind),
                        "{} in mode {mode} never reads a typed {kind:?}",
                        seed.name
                    );
                }
                for kind in &kinds {
                    assert!(
                        expected.contains(kind),
                        "{} in mode {mode} reads a typed {kind:?}",
                        seed.name
                    );
                }

                // A second byte of 7 makes most frames keep their generated values instead, which need not encode, so
                // only the oracle's own checks apply.
                for first in u8::MIN..=u8::MAX {
                    oracles::acceptor_state_machine(&input(first, 7));
                }
            }
        }
    }

    return;

    // The client PDUs that each phase of the connection sequence reads, after MS-RDPBCGR 1.3.1.1, and in a
    // reactivation the input the client sent before it, after MS-RDPBCGR 1.3.1.3.
    // The client may send input once it has sent its Confirm Active (MS-RDPBCGR 1.3.1.1).
    // The acceptor also tolerates an Initiate Multitransport Response that arrives during finalization, a timing
    // MS-RDPBCGR 3.2.5.15.1 leaves open.
    fn read_in(state: &str, reactivation: bool) -> &'static [AcceptorPduKind] {
        match state {
            "InitiationWaitRequest" => &[AcceptorPduKind::ConnectionRequest],
            "BasicSettingsWaitInitial" => &[AcceptorPduKind::ConnectInitial],
            "ChannelConnection" => &[
                AcceptorPduKind::ErectDomain,
                AcceptorPduKind::AttachUser,
                AcceptorPduKind::ChannelJoin,
            ],
            "SecureSettingsExchange" => &[AcceptorPduKind::ClientInfo],
            "CapabilitiesWaitConfirm" if reactivation => &[
                AcceptorPduKind::ConfirmActive,
                AcceptorPduKind::MultitransportResponse,
                AcceptorPduKind::FastPathInput,
                AcceptorPduKind::SlowPathInput,
            ],
            "CapabilitiesWaitConfirm" => &[AcceptorPduKind::ConfirmActive, AcceptorPduKind::MultitransportResponse],
            "ConnectionFinalization" => &[
                AcceptorPduKind::Synchronize,
                AcceptorPduKind::Control,
                AcceptorPduKind::FontList,
                AcceptorPduKind::MultitransportResponse,
                AcceptorPduKind::FastPathInput,
                AcceptorPduKind::SlowPathInput,
            ],
            state => panic!("no client PDU is listed for {state}"),
        }
    }
}

// oracle: spec MS-RDPBCGR §1.3.1.1 (the client PDUs that continue the connection sequence from each takeover state)
// oracle: mutant typed frame builder that stops carrying the credentials or the Info Packet flag the server expects,
// so that the acceptor rejects every typed Client Info PDU
#[test]
fn acceptor_state_machine_steps_correlated_typed_frames() {
    use ironrdp_fuzzing::oracles::{self, AcceptorConfig, AcceptorFrameMode, AcceptorPduKind};

    for config in ACCEPTOR_CONFIGS {
        let multitransport = AcceptorConfig::MESSAGE_CHANNEL | AcceptorConfig::MULTITRANSPORT;
        let requests_multitransport = config & multitransport == multitransport;
        let seeds = oracles::acceptor_state_machine_seeds(config)
            .into_iter()
            .filter_map(|seed| Some((seed.outcome.takeover?, seed)));
        for (takeover, seed) in seeds {
            let next: &[AcceptorPduKind] = match takeover.state {
                "InitiationWaitRequest" => &[AcceptorPduKind::ConnectionRequest],
                "BasicSettingsWaitInitial" => &[AcceptorPduKind::ConnectInitial],
                // When both sides support skipping the channel joins, the Attach User Confirm ends the phase.
                "ChannelConnection" if config & AcceptorConfig::SKIP_CHANNEL_JOIN != 0 => {
                    &[AcceptorPduKind::ErectDomain, AcceptorPduKind::AttachUser]
                }
                "ChannelConnection" => &[
                    AcceptorPduKind::ErectDomain,
                    AcceptorPduKind::AttachUser,
                    AcceptorPduKind::ChannelJoin,
                ],
                "SecureSettingsExchange" => &[AcceptorPduKind::ClientInfo],
                // The server sends its Initiate Multitransport Request before its Demand Active, so the response can
                // come first.
                "CapabilitiesWaitConfirm" if requests_multitransport && !takeover.reactivation => {
                    &[AcceptorPduKind::MultitransportResponse, AcceptorPduKind::ConfirmActive]
                }
                "CapabilitiesWaitConfirm" => &[AcceptorPduKind::ConfirmActive],
                "ConnectionFinalization" => &[AcceptorPduKind::Synchronize],
                state => panic!("no client PDU is listed for {state}"),
            };

            let header = &seed.bytes[..3];
            // A chunk whose second byte is 0 and whose other bytes run out builds a frame with the values the server
            // expects, of the kind the first byte selects.
            let frame = |first: u8| [AcceptorFrameMode::TYPED, 4, 0, first, 0, 0, 0];
            let mut input = header.to_vec();
            for kind in next {
                let first = (u8::MIN..=u8::MAX)
                    .find(|&first| {
                        let mut probe = input.clone();
                        probe.extend(frame(first));
                        oracles::acceptor_state_machine(&probe).typed_frames.last() == Some(kind)
                    })
                    .unwrap_or_else(|| panic!("{} never builds a typed {kind:?}", seed.name));
                input.extend(frame(first));
            }

            let outcome = oracles::acceptor_state_machine(&input);
            assert_eq!(outcome.stepped_typed_frames, next, "{}", seed.name);
        }
    }
}

// oracle: mutant acceptor honoring a dimension below 200 or ignoring one at 200 (a dimension of 199 keeps the server
// size and one of 200 is adopted, which the oracle's Demand Active check enforces)
#[rstest::rstest]
#[case::width_below_floor_keeps_server_size(0, 199)]
#[case::width_at_floor_is_adopted(0, 200)]
#[case::height_below_floor_keeps_server_size(2, 199)]
#[case::height_at_floor_is_adopted(2, 200)]
fn acceptor_state_machine_honors_desktop_sizes_from_the_floor(#[case] offset: usize, #[case] dimension: u16) {
    use ironrdp_fuzzing::oracles::{self, AcceptorConfig, AcceptorSeed, Takeover};

    let seed = oracles::acceptor_state_machine_seeds(AcceptorConfig::HONOR_DESKTOP_SIZE)
        .into_iter()
        .find(|seed| {
            seed.outcome.takeover
                == Some(Takeover {
                    reactivation: false,
                    state: "BasicSettingsWaitInitial",
                })
        })
        .expect("a seed takes over at the Connect Initial");
    // The Client Core Data of the Connect Initial is the first place the seed carries the requested size, as a width
    // followed by a height.
    let requested = AcceptorSeed::CLIENT_DESKTOP_SIZE;
    let requested = [requested.width.to_le_bytes(), requested.height.to_le_bytes()].concat();
    let at = seed
        .bytes
        .windows(requested.len())
        .position(|window| window == requested)
        .expect("the seed carries the requested desktop size")
        + offset;

    let mut input = seed.bytes;
    input[at..at + 2].copy_from_slice(&dimension.to_le_bytes());
    assert!(oracles::acceptor_state_machine(&input).accepted);
}
