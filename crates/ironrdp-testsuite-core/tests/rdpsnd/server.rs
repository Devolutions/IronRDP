//! Server-side tests for `ironrdp-rdpsnd`.
//!
//! Two layers:
//! - the crate-private `negotiate_formats` helper, exposed to this testsuite via
//!   the rdpsnd crate's private `__test` feature (the lib itself has no inline
//!   test harness — `test = false`);
//! - the `SvcProcessor` negotiation wiring, driven black-box through the public
//!   surface (no `__test` shim needed).

use std::sync::{Arc, Mutex};

use ironrdp_core::{decode, encode_vec};
use ironrdp_dvc::pdu::CreationStatus;
use ironrdp_dvc::{DvcMessage, DvcProcessor as _, DvcServerProcessor as _};
use ironrdp_rdpsnd::pdu::{
    AudioFormat, AudioFormatFlags, ClientAudioFormatPdu, ClientAudioOutputPdu, QualityMode, QualityModePdu,
    ServerAudioOutputPdu, TrainingConfirmPdu, Version, WaveConfirmPdu, WaveFormat,
};
use ironrdp_rdpsnd::server::{
    ConfirmKind, NegotiatedFormat, RdpsndDvcServer, RdpsndError, RdpsndServer, RdpsndServerHandler, SentBlocks,
    negotiate_formats,
};
use ironrdp_svc::{StaticVirtualChannel, SvcMessage, SvcProcessor as _};

fn fmt(format: WaveFormat, rate: u32) -> AudioFormat {
    AudioFormat {
        format,
        n_channels: 2,
        n_samples_per_sec: rate,
        n_avg_bytes_per_sec: rate * 4,
        n_block_align: 4,
        bits_per_sample: 16,
        data: None,
    }
}

// ============================================================================
// `negotiate_formats` / AudioFormat::matches_for_negotiation helpers
// ============================================================================

#[test]
fn wformat_no_addresses_the_client_list_not_the_server_list() {
    // Server prefers AAC over PCM; the client lists them in the opposite
    // order. wFormatNo must follow the CLIENT's indices.
    let server = [fmt(WaveFormat::AAC_MS, 44100), fmt(WaveFormat::PCM, 44100)];
    let client = [fmt(WaveFormat::PCM, 44100), fmt(WaveFormat::AAC_MS, 44100)];

    let common = negotiate_formats(&server, &client);

    // Ordering follows the server's preference (AAC first)...
    assert_eq!(common.len(), 2);
    assert_eq!(common[0].format().format, WaveFormat::AAC_MS);
    assert_eq!(common[1].format().format, WaveFormat::PCM);
    // ...but each wFormatNo is the position in the CLIENT list.
    assert_eq!(common[0].wformat_no(), 1); // AAC is client index 1
    assert_eq!(common[1].wformat_no(), 0); // PCM is client index 0
}

#[test]
fn pcm_only_client_gets_a_valid_client_index() {
    // Regression for the --enable-aac trap: server advertises [AAC, PCM]
    // but a PCM-only client must get wFormatNo 0 (its sole index), not
    // PCM's server-list index of 1 (which the client would reject).
    let server = [fmt(WaveFormat::AAC_MS, 44100), fmt(WaveFormat::PCM, 44100)];
    let client = [fmt(WaveFormat::PCM, 44100)];

    let common = negotiate_formats(&server, &client);

    assert_eq!(common.len(), 1);
    assert_eq!(common[0].format().format, WaveFormat::PCM);
    assert_eq!(common[0].wformat_no(), 0);
}

#[test]
fn no_shared_format_yields_empty() {
    let server = [fmt(WaveFormat::OPUS, 48000)];
    let client = [fmt(WaveFormat::PCM, 44100)];
    assert!(negotiate_formats(&server, &client).is_empty());
}

#[test]
fn equality_ignores_derived_fields_but_not_extra_data() {
    let mut a = fmt(WaveFormat::PCM, 44100);
    let mut b = fmt(WaveFormat::PCM, 44100);

    // The two derived fields are computable and a client need not echo them —
    // differing there is still the same format.
    b.n_avg_bytes_per_sec = 0;
    b.n_block_align = 99;
    assert!(a.matches_for_negotiation(&b));

    // The codec extra-data blob IS significant (e.g. AAC config): a differing
    // `data` is a different format, even with identical WAVEFORMATEX fields.
    a.data = Some(vec![1, 2, 3]);
    b.data = None;
    assert!(!a.matches_for_negotiation(&b));

    // A differing identity field (sample rate) is a different format.
    let c = fmt(WaveFormat::PCM, 48000);
    assert!(!a.matches_for_negotiation(&c));
}

#[test]
fn non_pcm_requires_derived_avg_and_block_align() {
    // For non-PCM codecs, nAvgBytesPerSec / nBlockAlign are not freely derived
    // from channels×rate×bps — they must match for negotiation.
    let mut a = fmt(WaveFormat::ALAW, 22050);
    a.n_avg_bytes_per_sec = 44100;
    a.n_block_align = 2;
    a.bits_per_sample = 8;

    let mut b = a.clone();
    assert!(a.matches_for_negotiation(&b));

    b.n_avg_bytes_per_sec = 0;
    assert!(!a.matches_for_negotiation(&b));

    b = a.clone();
    b.n_block_align = 99;
    assert!(!a.matches_for_negotiation(&b));
}

#[test]
fn extra_data_must_match_for_otherwise_identical_formats() {
    // Two AAC formats identical in every WAVEFORMATEX field but carrying
    // different HEAACWAVEINFO extra data are genuinely incompatible and must
    // not be treated as a match (the MS-RDPEA 2.2.2.1.1 `data` case).
    let mut server = fmt(WaveFormat::AAC_MS, 44100);
    server.data = Some(vec![0x11, 0x90]);
    let mut client = fmt(WaveFormat::AAC_MS, 44100);
    client.data = Some(vec![0x12, 0x08]);

    assert!(negotiate_formats(&[server], &[client]).is_empty());
}

// ============================================================================
// `SvcProcessor` negotiation wiring (black-box, public surface only)
// ============================================================================

#[derive(Debug, Default)]
struct Recording {
    choose_format_calls: usize,
    start_calls: usize,
    chosen_wformat: Option<u16>,
    wave_confirms: Vec<(u8, u16)>,
    unconfirmed_waves: Vec<usize>,
    stop_calls: usize,
}

#[derive(Debug)]
struct FakeHandler {
    formats: Vec<AudioFormat>,
    rec: Arc<Mutex<Recording>>,
    start_ok: bool,
}

impl RdpsndServerHandler for FakeHandler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        let mut rec = self.rec.lock().expect("poisoned");
        rec.choose_format_calls += 1;
        let chosen = common.first();
        rec.chosen_wformat = chosen.map(NegotiatedFormat::wformat_no);
        chosen
    }

    fn start(&mut self, _format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        self.rec.lock().expect("poisoned").start_calls += 1;
        if self.start_ok {
            Ok(())
        } else {
            Err(Box::new(std::io::Error::other("simulated init failure")))
        }
    }

    fn stop(&mut self) {
        self.rec.lock().expect("poisoned").stop_calls += 1;
    }

    fn wave_confirm(&mut self, block_no: u8, timestamp: u16) {
        self.rec
            .lock()
            .expect("poisoned")
            .wave_confirms
            .push((block_no, timestamp));
    }

    fn unconfirmed_waves_changed(&mut self, unconfirmed: usize) {
        self.rec.lock().expect("poisoned").unconfirmed_waves.push(unconfirmed);
    }
}

/// Drive a fresh server through the handshake (server announce → client formats
/// → training confirm) so the negotiation (`choose_format` + `start`) runs.
/// Client version is V5 (< V6) to skip the optional Quality Mode step.
fn drive_to_ready(server: &mut RdpsndServer, client_formats: Vec<AudioFormat>) {
    server.start().expect("server announce");

    let client_af = ClientAudioOutputPdu::AudioFormat(ClientAudioFormatPdu {
        version: Version::V5,
        flags: AudioFormatFlags::empty(),
        formats: client_formats,
        volume_left: 0,
        volume_right: 0,
        pitch: 0,
        dgram_port: 0,
    });
    server
        .process(&encode_vec(&client_af).expect("encode client formats"))
        .expect("process client formats");

    let confirm = ClientAudioOutputPdu::TrainingConfirm(TrainingConfirmPdu {
        timestamp: 0,
        pack_size: 0,
    });
    server
        .process(&encode_vec(&confirm).expect("encode training confirm"))
        .expect("process training confirm");
}

#[test]
fn processor_skips_choose_format_when_nothing_in_common() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(&rec),
        start_ok: true,
    }));

    // Server offers only PCM; client offers only AAC → no common format.
    drive_to_ready(&mut server, vec![fmt(WaveFormat::AAC_MS, 44100)]);

    {
        let rec = rec.lock().expect("poisoned");
        assert_eq!(
            rec.choose_format_calls, 0,
            "choose_format must be skipped when common is empty"
        );
        assert_eq!(rec.start_calls, 0);
    }
    // Nothing negotiated → no format committed.
    assert!(server.wave(vec![0; 4], 0).is_err());
}

#[test]
fn processor_calls_start_once_and_streams_on_success() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(&rec),
        start_ok: true,
    }));

    drive_to_ready(&mut server, vec![fmt(WaveFormat::PCM, 44100)]);

    {
        let rec = rec.lock().expect("poisoned");
        assert_eq!(rec.choose_format_calls, 1);
        assert_eq!(rec.start_calls, 1, "start must be called exactly once");
        assert_eq!(rec.chosen_wformat, Some(0)); // PCM is the client's only entry
    }
    // Format committed → waves stream.
    assert!(server.wave(vec![0; 4], 0).is_ok());
}

#[test]
fn processor_declines_when_start_fails() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(&rec),
        start_ok: false, // simulate an encoder/init failure
    }));

    drive_to_ready(&mut server, vec![fmt(WaveFormat::PCM, 44100)]);

    assert_eq!(rec.lock().expect("poisoned").start_calls, 1);
    // `start` returned Err → the crate rolls `format_no` back to None and
    // declines, so no audio is streamed — rather than a silent
    // "negotiated, no audio" state with a committed format and no producer.
    assert!(server.wave(vec![0; 4], 0).is_err());
}

#[test]
fn is_ready_only_once_a_format_is_committed() {
    let server_with = |start_ok| {
        RdpsndServer::new(Box::new(FakeHandler {
            formats: vec![fmt(WaveFormat::PCM, 44100)],
            rec: Arc::new(Mutex::new(Recording::default())),
            start_ok,
        }))
    };

    let pcm = fmt(WaveFormat::PCM, 44100);
    let format = negotiate_formats(core::slice::from_ref(&pcm), core::slice::from_ref(&pcm)).remove(0);

    let mut negotiated = server_with(true);
    assert!(!negotiated.is_ready(), "not ready before the handshake");
    // The failure the server's dispatch guard exists to avoid: before
    // negotiation, the calls it protects error out.
    assert!(negotiated.wave(vec![0; 16], 0).is_err());
    // oracle: mutant dropping the wave without an error on a server whose channel never started
    assert!(negotiated.wave_in_format(&format, vec![0; 16], 0).is_err());
    assert!(negotiated.set_volume(0xFFFF, 0xFFFF).is_err());
    drive_to_ready(&mut negotiated, vec![fmt(WaveFormat::PCM, 44100)]);
    assert!(negotiated.is_ready());
    // Once is_ready() holds, the call it guards goes through.
    assert!(negotiated.wave(vec![0; 16], 0).is_ok());

    let mut nothing_in_common = server_with(true);
    drive_to_ready(&mut nothing_in_common, vec![fmt(WaveFormat::AAC_MS, 44100)]);
    assert!(!nothing_in_common.is_ready());
    // oracle: mutant taking a wave before any format is negotiated for one the client did not accept, and dropping it
    assert!(nothing_in_common.wave_in_format(&format, vec![0; 16], 0).is_err());

    let mut start_failed = server_with(false);
    drive_to_ready(&mut start_failed, vec![fmt(WaveFormat::PCM, 44100)]);
    assert!(!start_failed.is_ready());
}

#[test]
fn wave_carries_the_capture_timestamp_the_client_echoes() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(&rec),
        start_ok: true,
    }));

    drive_to_ready(&mut server, vec![fmt(WaveFormat::PCM, 44100)]);

    // A capture time past the 16-bit range: the wire field carries its low
    // bits, which is what the client echoes back in the Wave Confirm PDU.
    let messages = server.wave(vec![0; 8], 0x0001_2345).expect("wave");
    let chunks = StaticVirtualChannel::chunkify(messages.into()).expect("chunkify wave");
    let expected = 0x2345u16.to_le_bytes();
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk.filled().windows(2).any(|w| w == expected)),
        "wTimeStamp is missing from the encoded wave"
    );
}

#[test]
fn wave_confirm_reaches_the_handler() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(&rec),
        start_ok: true,
    }));

    drive_to_ready(&mut server, vec![fmt(WaveFormat::PCM, 44100)]);

    let confirm = ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu {
        timestamp: 0x2345,
        block_no: 7,
    });
    server
        .process(&encode_vec(&confirm).expect("encode wave confirm"))
        .expect("process wave confirm");

    // Without this the server cannot tell how long the client held the data:
    // the echo is the only latency signal MS-RDPEA gives it.
    assert_eq!(rec.lock().expect("poisoned").wave_confirms, vec![(7, 0x2345)]);
}

#[test]
fn repeated_and_unmatched_wave_confirms_still_reach_the_handler() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(&rec),
        start_ok: true,
    }));

    drive_to_ready(&mut server, vec![fmt(WaveFormat::PCM, 44100)]);
    server.wave(vec![0; 8], 0x0100).expect("wave");
    server.wave(vec![0; 8], 0x0200).expect("wave");

    // Windows clients and xfreerdp3 confirm each block twice (on receipt, then
    // later), a third confirm or one naming a block the server has no record
    // of can still arrive, and a single-confirm client leaves block 1 with one
    // confirm only. The server's own bookkeeping for these must not hide any
    // of them from the handler.
    for (block_no, timestamp) in [(0, 0x0100), (0, 0x0340), (0, 0x0350), (9, 0x0360), (1, 0x0200)] {
        let confirm = ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu { timestamp, block_no });
        server
            .process(&encode_vec(&confirm).expect("encode wave confirm"))
            .expect("process wave confirm");
    }

    assert_eq!(
        rec.lock().expect("poisoned").wave_confirms,
        vec![(0, 0x0100), (0, 0x0340), (0, 0x0350), (9, 0x0360), (1, 0x0200)]
    );

    // Block 0: first, second, then a third with nothing left to match. Block 9
    // was never sent. Block 1: first only.
    let stats = server.stats();
    assert_eq!(stats.waves_sent, 2);
    assert_eq!(stats.confirms, 5);
    assert_eq!(stats.second_confirms, 1);
    assert_eq!(stats.unmatched_confirms, 2);
    assert_eq!(stats.stale_confirms, 0);
    assert_eq!(stats.never_confirmed, 0);
}

#[test]
fn block_number_wrap_counts_unconfirmed_waves_and_stale_confirms() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(&rec),
        start_ok: true,
    }));

    drive_to_ready(&mut server, vec![fmt(WaveFormat::PCM, 44100)]);

    // 258 waves 10 ms apart: blocks 0 and 1 come round again while their
    // first waves are still unconfirmed.
    for i in 0..258u32 {
        server.wave(vec![0; 8], i * 10).expect("wave");
    }

    // A late confirm for the first wave under block 0 (sent at 0, held 500 ms)
    // predates the second wave's send at 2560, then that wave's own confirm.
    for (block_no, timestamp) in [(0, 500), (0, 2600)] {
        let confirm = ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu { timestamp, block_no });
        server
            .process(&encode_vec(&confirm).expect("encode wave confirm"))
            .expect("process wave confirm");
    }

    let stats = server.stats();
    assert_eq!(stats.waves_sent, 258);
    assert_eq!(stats.bytes_sent, 258 * 8);
    assert_eq!(stats.never_confirmed, 2);
    assert_eq!(stats.confirms, 2);
    assert_eq!(stats.stale_confirms, 1);
    assert_eq!(stats.second_confirms, 0);
    assert_eq!(stats.unmatched_confirms, 0);
    assert_eq!(rec.lock().expect("poisoned").wave_confirms, vec![(0, 500), (0, 2600)]);
    // oracle: mutant firing unconfirmed_waves_changed when a wraparound send overwrites an already-unconfirmed slot.
    assert_eq!(
        rec.lock().expect("poisoned").unconfirmed_waves,
        (1..=256).chain([255]).collect::<Vec<_>>()
    );
}

#[test]
fn late_confirm_for_a_reused_block_number_is_stale() {
    let mut blocks = SentBlocks::default();

    assert_eq!(blocks.record(5, 1000), None);
    assert_eq!(blocks.confirm(5, 1000), ConfirmKind::First(1000));

    // 256 waves later block 5 is reused before the old wave's second confirm
    // arrives. That confirm carries the old wave's timestamp plus its hold
    // time, which still precedes the new send.
    assert_eq!(blocks.record(5, 2000), None);
    assert_eq!(blocks.confirm(5, 1700), ConfirmKind::Stale);

    // The stale confirm must not consume the new wave's slot.
    assert_eq!(blocks.confirm(5, 2005), ConfirmKind::First(2000));
    assert_eq!(blocks.confirm(5, 1999), ConfirmKind::Stale);
    assert_eq!(blocks.confirm(5, 2400), ConfirmKind::Second(2000));
    assert_eq!(blocks.confirm(5, 2400), ConfirmKind::Unmatched);
}

#[test]
fn stale_check_follows_the_u16_timestamp_wrap() {
    let mut blocks = SentBlocks::default();

    blocks.record(7, 0x0010);
    // 0xFFF0 is 32 ms before 0x0010 across the wrap, so it predates the send.
    assert_eq!(blocks.confirm(7, 0xFFF0), ConfirmKind::Stale);
    assert_eq!(blocks.confirm(7, 0x0030), ConfirmKind::First(0x0010));

    blocks.record(8, 0xFFF0);
    // 0x0010 is 32 ms after 0xFFF0 across the wrap.
    assert_eq!(blocks.confirm(8, 0x0010), ConfirmKind::First(0xFFF0));
}

// oracle: mutant reporting second, unmatched, or stale confirms as unconfirmed wave transitions.
#[test]
fn unconfirmed_waves_changed_tracks_sends_and_first_valid_confirms() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(&rec),
        start_ok: true,
    }));

    drive_to_ready(&mut server, vec![fmt(WaveFormat::PCM, 44100)]);
    server.wave(vec![0; 8], 0x0100).expect("wave 0");
    server.wave(vec![0; 8], 0x0200).expect("wave 1");
    assert_eq!(rec.lock().expect("poisoned").unconfirmed_waves, vec![1, 2]);

    // First confirm for block 0 reduces the unconfirmed count to 1.
    // Second confirm for block 0, third (unmatched) confirm for block 0,
    // unmatched confirm for block 9, and stale confirm for block 1 (0x0050 < 0x0200)
    // must not invoke `unconfirmed_waves_changed`.
    for (block_no, timestamp) in [(0, 0x0100), (0, 0x0340), (0, 0x0350), (9, 0x0360), (1, 0x0050)] {
        // oracle: spec MS-RDPEA §2.2.3.8
        let confirm = ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu { timestamp, block_no });
        server
            .process(&encode_vec(&confirm).expect("encode wave confirm"))
            .expect("process wave confirm");
    }
    assert_eq!(rec.lock().expect("poisoned").unconfirmed_waves, vec![1, 2, 1]);

    // First valid confirm for block 1 reduces the unconfirmed count to 0.
    // oracle: spec MS-RDPEA §2.2.3.8
    let confirm = ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu {
        timestamp: 0x0210,
        block_no: 1,
    });
    server
        .process(&encode_vec(&confirm).expect("encode wave confirm"))
        .expect("process wave confirm");
    assert_eq!(rec.lock().expect("poisoned").unconfirmed_waves, vec![1, 2, 1, 0]);
}

// ============================================================================
// Static channel and AUDIO_PLAYBACK_DVC sharing one stream
// ============================================================================

fn dynamic_server(rec: &Arc<Mutex<Recording>>) -> (RdpsndServer, RdpsndDvcServer) {
    RdpsndServer::new_dynamic(Box::new(FakeHandler {
        formats: vec![fmt(WaveFormat::PCM, 44100)],
        rec: Arc::clone(rec),
        start_ok: true,
    }))
}

fn decode_dvc(message: &DvcMessage) -> Vec<u8> {
    encode_vec(message.as_ref()).expect("encode")
}

// oracle: spec MS-RDPEA §3.1.3 (Windows tries the dynamic channel first, and the static channel only if that fails)
#[test]
fn the_static_channel_opens_only_once_the_client_declines_the_dynamic_one() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let (mut rdpsnd, mut dvc) = dynamic_server(&rec);

    assert!(rdpsnd.start().expect("start").is_empty());
    assert!(rdpsnd.start_deferred().is_none(), "the client has not answered yet");

    dvc.creation_failed(7, CreationStatus::NO_LISTENER);

    let messages: Vec<SvcMessage> = rdpsnd.start_deferred().expect("fallback start").into();
    let [message] = messages.as_slice() else {
        panic!("expected one message, got {}", messages.len());
    };
    // oracle: spec MS-RDPEA §3.3.5.1.1.1 (the first message is the Server Audio Formats and Version PDU)
    let encoded = message.encode_unframed_pdu().expect("encode");
    let ServerAudioOutputPdu::AudioFormat(formats) = decode(&encoded).expect("decode") else {
        panic!("expected the server audio formats");
    };
    assert_eq!(formats.formats, vec![fmt(WaveFormat::PCM, 44100)]);
}

// oracle: spec MS-RDPEA §3.1.3 (the static channel is tried only if creating the dynamic one fails)
#[test]
fn the_static_channel_stays_silent_once_the_dynamic_one_opens() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let (mut rdpsnd, mut dvc) = dynamic_server(&rec);

    assert!(rdpsnd.start().expect("start").is_empty());
    let messages = dvc.start(7).expect("dvc start");
    // oracle: spec MS-RDPEA §3.3.5.1.1.1 (the first message is the Server Audio Formats and Version PDU)
    let [message] = messages.as_slice() else {
        panic!("expected one message, got {}", messages.len());
    };
    assert!(matches!(
        decode::<ServerAudioOutputPdu<'_>>(&decode_dvc(message)).expect("decode"),
        ServerAudioOutputPdu::AudioFormat(_)
    ));

    assert!(rdpsnd.start_deferred().is_none());
}

fn client_formats(version: Version) -> ClientAudioOutputPdu {
    client_formats_of(version, vec![fmt(WaveFormat::PCM, 44100)])
}

fn client_formats_of(version: Version, formats: Vec<AudioFormat>) -> ClientAudioOutputPdu {
    ClientAudioOutputPdu::AudioFormat(ClientAudioFormatPdu {
        version,
        flags: AudioFormatFlags::ALIVE | AudioFormatFlags::VOLUME,
        formats,
        volume_left: 0,
        volume_right: 0,
        pitch: 0,
        dgram_port: 0,
    })
}

/// Negotiates on the dynamic channel with a version 8 client that supports volume changes.
fn negotiate_on_dvc(dvc: &mut RdpsndDvcServer) {
    negotiate_formats_on_dvc(dvc, vec![fmt(WaveFormat::PCM, 44100)]);
}

fn negotiate_formats_on_dvc(dvc: &mut RdpsndDvcServer, formats: Vec<AudioFormat>) {
    dvc.start(7).expect("dvc start");
    dvc.process(
        7,
        &encode_vec(&client_formats_of(Version::V8, formats)).expect("encode client formats"),
    )
    .expect("process client formats");
    let quality = ClientAudioOutputPdu::QualityMode(QualityModePdu {
        quality_mode: QualityMode::High,
    });
    dvc.process(7, &encode_vec(&quality).expect("encode quality mode"))
        .expect("process quality mode");
    let confirm = ClientAudioOutputPdu::TrainingConfirm(TrainingConfirmPdu {
        timestamp: 0,
        pack_size: 0,
    });
    dvc.process(7, &encode_vec(&confirm).expect("encode training confirm"))
        .expect("process training confirm");
}

// oracle: mutant the static channel sending on a stream negotiated on the dynamic channel and advancing its block number
#[test]
fn the_channel_without_the_stream_cannot_send() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let (mut rdpsnd, mut dvc) = dynamic_server(&rec);
    negotiate_on_dvc(&mut dvc);

    assert!(rdpsnd.wave(vec![0; 8], 0).is_err());
    assert!(rdpsnd.set_volume(0xFFFF, 0xFFFF).is_err());
    assert!(rdpsnd.close().is_err());

    let messages = dvc.wave(vec![0; 8], 0).expect("wave on the dynamic channel");
    let [message] = messages.as_slice() else {
        panic!("expected one message, got {}", messages.len());
    };
    let ServerAudioOutputPdu::Wave2(wave) = decode::<ServerAudioOutputPdu<'_>>(&decode_dvc(message)).expect("decode")
    else {
        panic!("expected a Wave2 PDU");
    };
    assert_eq!(wave.block_no, 0);
}

#[test]
fn a_wave_can_name_another_accepted_format_than_the_chosen_one() {
    let opus = fmt(WaveFormat::OPUS, 48000);
    let pcm = fmt(WaveFormat::PCM, 44100);
    let (_rdpsnd, mut dvc) = RdpsndServer::new_dynamic(Box::new(FakeHandler {
        formats: vec![opus.clone(), pcm.clone()],
        rec: Arc::new(Mutex::new(Recording::default())),
        start_ok: true,
    }));
    let client = [pcm.clone(), opus.clone()];
    negotiate_formats_on_dvc(&mut dvc, client.to_vec());
    let common = negotiate_formats(&[opus, pcm], &client);
    let [chosen, other] = common.as_slice() else {
        panic!("expected two common formats, got {}", common.len());
    };

    let mut block_numbers = Vec::new();
    let mut format_numbers = Vec::new();
    let mut first_bytes = Vec::new();
    for messages in [
        dvc.wave(vec![1; 8], 0),
        dvc.wave_in_format(other, vec![2; 8], 20)
            .map(|sent| sent.expect("this client accepted the format")),
        dvc.wave(vec![3; 8], 40),
        dvc.wave_in_format(chosen, vec![4; 8], 60)
            .map(|sent| sent.expect("this client accepted the format")),
    ] {
        for message in messages.expect("wave in an accepted format") {
            let bytes = decode_dvc(&message);
            let ServerAudioOutputPdu::Wave2(wave) = decode::<ServerAudioOutputPdu<'_>>(&bytes).expect("decode") else {
                panic!("expected a Wave2 PDU");
            };
            block_numbers.push(wave.block_no);
            format_numbers.push(wave.format_no);
            first_bytes.push(wave.data[0]);
        }
    }
    // oracle: spec MS-RDPEA §3.3.5.2.1.8 (wFormatNo is the index of the data's format in the client's list)
    // The client listed PCM at 0 and Opus, which the handler chose, at 1.
    assert_eq!(format_numbers, [1, 0, 1, 1]);
    // oracle: spec MS-RDPEA §3.3.5.2.1.8 (cBlockNo is one more than that of the last audio sample sent)
    let steps: Vec<u8> = block_numbers
        .windows(2)
        .map(|pair| pair[1].wrapping_sub(pair[0]))
        .collect();
    assert_eq!(steps, [1, 1, 1]);
    // oracle: spec MS-RDPEA §2.2.3.10 (a Wave2 PDU transmits the audio data), with a first byte the test chose per wave
    assert_eq!(first_bytes, [1, 2, 3, 4]);
}

// oracle: spec MS-RDPEA §3.3.5.2.1.1 (a WaveInfo PDU's wFormatNo is the index of its format in the client's list)
#[test]
fn a_wave_below_version_8_names_its_own_format_in_the_wave_info_pdu() {
    let opus = fmt(WaveFormat::OPUS, 48000);
    let pcm = fmt(WaveFormat::PCM, 44100);
    let mut server = RdpsndServer::new(Box::new(FakeHandler {
        formats: vec![opus.clone(), pcm.clone()],
        rec: Arc::new(Mutex::new(Recording::default())),
        start_ok: true,
    }));
    let client = [pcm.clone(), opus.clone()];
    drive_to_ready(&mut server, client.to_vec());
    let common = negotiate_formats(&[opus, pcm], &client);
    let [_chosen, other] = common.as_slice() else {
        panic!("expected two common formats, got {}", common.len());
    };

    let messages: Vec<SvcMessage> = server
        .wave_in_format(other, vec![0; 8], 0)
        .expect("wave in an accepted format")
        .expect("this client accepted the format")
        .into();
    let encoded = messages[0].encode_unframed_pdu().expect("encode");
    let ServerAudioOutputPdu::Wave(info) = decode::<ServerAudioOutputPdu<'_>>(&encoded).expect("decode") else {
        panic!("expected a WaveInfo PDU");
    };
    // The client listed PCM at 0 and Opus, which the handler chose, at 1.
    assert_eq!(info.format_no, 0);
}

#[test]
fn a_format_the_client_did_not_accept_is_dropped_and_uses_no_block_number() {
    let opus = fmt(WaveFormat::OPUS, 48000);
    let pcm = fmt(WaveFormat::PCM, 44100);
    let earlier = negotiate_formats(&[opus.clone(), pcm.clone()], &[pcm, opus.clone()]);

    let rec = Arc::new(Mutex::new(Recording::default()));
    let (_rdpsnd, mut dvc) = dynamic_server(&rec);
    negotiate_on_dvc(&mut dvc);
    let send_accepted = |dvc: &mut RdpsndDvcServer| {
        let messages = dvc
            .wave_in_format(&earlier[1], vec![0; 8], 0)
            .expect("wave in an accepted format")
            .expect("this client accepted the format");
        let bytes = decode_dvc(&messages[0]);
        let ServerAudioOutputPdu::Wave2(wave) = decode::<ServerAudioOutputPdu<'_>>(&bytes).expect("decode") else {
            panic!("expected a Wave2 PDU");
        };
        wave.block_no
    };
    let block_no_before = send_accepted(&mut dvc);

    // This client did not list Opus.
    let dropped = dvc.wave_in_format(&earlier[0], vec![0; 8], 0);
    // oracle: mutant sending a wave in a format this client did not list, or taking it for an error, here and below
    assert!(dropped.expect("a format that is not accepted is no error").is_none());

    // The index kept with this one points at PCM in this client's list, and is not used.
    let swapped = negotiate_formats(core::slice::from_ref(&opus), core::slice::from_ref(&opus));
    let dropped = dvc.wave_in_format(&swapped[0], vec![0; 8], 0);
    assert!(dropped.expect("a format that is not accepted is no error").is_none());

    let block_no = send_accepted(&mut dvc);
    // oracle: spec MS-RDPEA §3.3.5.2.1.8 (cBlockNo is one more than that of the last audio sample sent)
    assert_eq!(block_no.wrapping_sub(block_no_before), 1);
}

// oracle: spec MS-RDPEA §3.3.5.2.1.8 (wFormatNo is the index of the data's format in the client's list)
#[test]
fn a_format_kept_from_an_earlier_connection_goes_out_with_this_clients_index() {
    let opus = fmt(WaveFormat::OPUS, 48000);
    let pcm = fmt(WaveFormat::PCM, 44100);
    let offered = [opus.clone(), pcm.clone()];
    // The earlier client listed PCM at 0, and this one lists it at 1.
    let earlier = negotiate_formats(&offered, &[pcm.clone(), opus.clone()]);
    let (_rdpsnd, mut dvc) = RdpsndServer::new_dynamic(Box::new(FakeHandler {
        formats: offered.to_vec(),
        rec: Arc::new(Mutex::new(Recording::default())),
        start_ok: true,
    }));
    negotiate_formats_on_dvc(&mut dvc, vec![opus, pcm]);

    let messages = dvc
        .wave_in_format(&earlier[1], vec![0; 8], 0)
        .expect("wave in a listed format")
        .expect("this client listed the format");
    let bytes = decode_dvc(&messages[0]);
    let ServerAudioOutputPdu::Wave2(wave) = decode::<ServerAudioOutputPdu<'_>>(&bytes).expect("decode") else {
        panic!("expected a Wave2 PDU");
    };
    assert_eq!(wave.format_no, 1);
}

// oracle: spec MS-RDPEA §2.2.3.3 (the WaveInfo PDU, the only way to send audio below version 8, MUST be sent using
// static virtual channels)
#[test]
fn a_client_below_version_8_on_the_dynamic_channel_falls_back_to_the_static_one() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let (mut rdpsnd, mut dvc) = dynamic_server(&rec);

    assert!(rdpsnd.start().expect("start").is_empty());
    dvc.start(7).expect("dvc start");
    let replies = dvc
        .process(
            7,
            &encode_vec(&client_formats(Version::V6)).expect("encode client formats"),
        )
        .expect("process client formats");
    assert!(replies.is_empty(), "no training on the dynamic channel");
    assert!(dvc.wave(vec![0; 8], 0).is_err());

    let messages: Vec<SvcMessage> = rdpsnd.start_deferred().expect("fallback start").into();
    let [message] = messages.as_slice() else {
        panic!("expected one message, got {}", messages.len());
    };
    let encoded = message.encode_unframed_pdu().expect("encode");
    assert!(matches!(
        decode::<ServerAudioOutputPdu<'_>>(&encoded).expect("decode"),
        ServerAudioOutputPdu::AudioFormat(_)
    ));
}

// oracle: mutant the handler stopped again when the processors sharing the stream are dropped, or not stopped when
// the client closes the dynamic channel
#[test]
fn closing_the_dynamic_channel_stops_the_stream_once() {
    let rec = Arc::new(Mutex::new(Recording::default()));
    let (rdpsnd, mut dvc) = dynamic_server(&rec);

    negotiate_on_dvc(&mut dvc);
    assert!(dvc.is_ready());
    assert!(!rdpsnd.is_ready(), "the stream runs on the dynamic channel");

    dvc.close(7);
    assert_eq!(rec.lock().expect("poisoned").stop_calls, 1);
    assert!(!dvc.is_ready());

    drop(dvc);
    drop(rdpsnd);
    assert_eq!(rec.lock().expect("poisoned").stop_calls, 1);
}

// oracle: mutant leaving RdpsndServer or RdpsndDvcServer without a 256 KiB message size bound.
#[test]
fn rdpsnd_servers_bound_inbound_messages() {
    let (rdpsnd, dvc) = dynamic_server(&Arc::new(Mutex::new(Recording::default())));

    assert_eq!(rdpsnd.max_message_size(), Some(256 * 1024));
    assert_eq!(dvc.max_message_size(), Some(256 * 1024));
}
