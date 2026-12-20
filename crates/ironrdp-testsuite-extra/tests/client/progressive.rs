use ironrdp_graphics::progressive::{COEFFICIENTS_PER_COMPONENT, ProgressiveDecoder, encode_first_pass};
use ironrdp_pdu::codecs::rfx::RfxRectangle;
use ironrdp_pdu::codecs::rfx::progressive::{
    ComponentCodecQuant, ProgressiveBlock, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu, ProgressiveRegion,
    ProgressiveTile, TileSimple, encode_progressive_stream,
};
use rstest::rstest;

fn component(sample: i16) -> Vec<u8> {
    let mut samples = [sample; COEFFICIENTS_PER_COMPONENT];
    let mut bytes = vec![0; 8192];
    let lossless = ComponentCodecQuant::LOSSLESS;
    let len = encode_first_pass(&mut samples, &mut bytes, &lossless, &lossless, false).unwrap();
    bytes.truncate(len);
    bytes
}

pub(super) fn frame(count: usize) -> Vec<u8> {
    let levels = (-4..=4).map(|i| component(i * 24)).collect::<Vec<_>>();
    let tiles = (0..u16::try_from(count).unwrap())
        .map(|i| {
            ProgressiveTile::Simple(TileSimple {
                quant_idx_y: 0,
                quant_idx_cb: 0,
                quant_idx_cr: 0,
                x_idx: i % 16,
                y_idx: i / 16,
                flags: 0,
                y_data: &levels[usize::from(i) % levels.len()],
                cb_data: &levels[4],
                cr_data: &levels[4],
                tail_data: &[],
            })
        })
        .collect();
    encode_progressive_stream(&[
        ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
            frame_index: 0,
            region_count: 1,
        }),
        ProgressiveBlock::Region(ProgressiveRegion {
            tile_size: 64,
            rects: vec![RfxRectangle {
                x: 7,
                y: 3,
                width: 1015,
                height: 828,
            }],
            quant_vals: vec![ComponentCodecQuant::LOSSLESS],
            quant_prog_vals: vec![],
            flags: 0,
            tiles,
        }),
        ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
    ])
    .unwrap()
}

// oracle: reference the serial decoder applies the same tile passes in wire order without workers.
#[rstest]
#[case::one_tile(1)]
#[case::below_threshold(31)]
#[case::at_threshold(32)]
#[case::above_threshold(33)]
#[case::one_full_batch(192)]
#[case::two_balanced_batches(193)]
fn worker_tiles_match_serial_decoding(#[case] count: usize) {
    let stream = frame(count);
    let mut decoder = ProgressiveDecoder::with_executor(ironrdp_client::__test_progressive_executor());
    assert_matches_serial(&mut decoder, count, &stream);
}

fn assert_matches_serial(decoder: &mut ProgressiveDecoder, count: usize, stream: &[u8]) {
    let expected = ProgressiveDecoder::new()
        .decode_bitmap(1, 0, 1024, 832, stream)
        .unwrap();
    let actual = decoder.decode_bitmap(1, 0, 1024, 832, stream).unwrap();

    assert_eq!(expected.len(), count);
    assert_eq!(actual.len(), count);
    for pair in expected.windows(2) {
        assert_ne!(pair[0].pixels, pair[1].pixels);
    }
    for (tile, reference) in actual.iter().zip(expected) {
        assert_eq!((tile.x_idx, tile.y_idx), (reference.x_idx, reference.y_idx));
        assert_eq!(tile.update_rectangles, reference.update_rectangles);
        assert_eq!(tile.pixels, reference.pixels);
    }
}

// oracle: mutant Run every tile on the caller even when the pool is available.
#[rstest]
#[case::small_update(31, false)]
#[case::at_threshold(32, true)]
#[case::multiple_batches(193, true)]
fn large_updates_use_both_the_caller_and_a_worker(#[case] count: usize, #[case] parallel: bool) {
    use std::sync::mpsc;
    use std::thread;

    let caller = thread::current().id();
    let (send, done) = mpsc::channel();
    let executor = ironrdp_client::__test_progressive_threads(move || {
        send.send(thread::current().id()).unwrap();
    });
    let mut decoder = ProgressiveDecoder::with_executor(executor);
    assert_matches_serial(&mut decoder, count, &frame(count));

    // Decoding joins every job before returning, so no scheduling deadline is needed.
    let threads = done.try_iter().collect::<Vec<_>>();
    assert_eq!(threads.len(), count);
    assert!(threads.contains(&caller));
    assert_eq!(threads.iter().any(|id| *id != caller), parallel);
}

// oracle: mutant Keep a single lease for the entire REGION.
#[rstest]
#[case::one_batch(192, 1)]
#[case::just_over_the_limit(193, 2)]
fn the_caller_releases_and_reacquires_workers_between_batches(#[case] count: usize, #[case] leases: usize) {
    use ironrdp_client::{__test_progressive_leases, __test_progressive_threads};

    // No other session can take this isolated pool. A second successful
    // try_lock requires the first guard to have been dropped.
    let mut decoder = ProgressiveDecoder::with_executor(__test_progressive_threads(|| {}));
    let stream = frame(count);
    let before = __test_progressive_leases();
    let tiles = decoder.decode_bitmap(1, 0, 1024, 832, &stream).unwrap();
    assert_eq!(tiles.len(), count);
    assert_eq!(__test_progressive_leases() - before, leases);
}

// oracle: mutant Spawn a worker on a single CPU or one per spare CPU on large hosts.
#[rstest]
#[case::caller_only(1, 0)]
#[case::one_spare(2, 1)]
#[case::two_spare(3, 2)]
#[case::more_spares_than_workers(4, 2)]
fn the_pool_reserves_the_caller_and_caps_workers_at_two(#[case] cores: usize, #[case] expected: usize) {
    assert_eq!(
        ironrdp_client::__test_progressive_worker_count(cores).unwrap(),
        expected
    );
}

// oracle: mutant a blocking worker lease holds the second session until the first finishes.
#[test]
fn another_session_can_decode_while_the_workers_are_busy() {
    use core::time::Duration;
    use std::sync::mpsc;

    let stream = frame(193);
    let lease = ironrdp_client::__test_hold_progressive_workers();
    let (sender, receiver) = mpsc::sync_channel(1);
    let other = std::thread::spawn(move || {
        let tiles = ProgressiveDecoder::with_executor(ironrdp_client::__test_progressive_executor())
            .decode_bitmap(1, 0, 1024, 832, &stream)
            .unwrap();
        let shared = ironrdp_client::__test_progressive_jobs();
        sender.send((tiles.len(), shared)).unwrap();
    });

    // Use a timeout only to break a deadlock.
    // Release the lease before joining even when decoding blocked.
    let completed = receiver.recv_timeout(Duration::from_secs(5));
    drop(lease);
    other.join().unwrap();
    assert_eq!(completed, Ok((193, 193)));
}

// oracle: mutant caching a failed pool forever or starting another worker for every batch.
#[tokio::test(start_paused = true)]
async fn a_temporary_worker_start_failure_falls_back_and_can_recover() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::time::Duration;
    use std::sync::Arc;

    let attempts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&attempts);
    let executor = ironrdp_client::__test_progressive_start(move || {
        if count.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    });
    let mut decoder = ProgressiveDecoder::with_executor(executor);
    let stream = frame(193);
    assert_matches_serial(&mut decoder, 193, &stream);
    assert_matches_serial(&mut decoder, 193, &stream);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_matches_serial(&mut decoder, 193, &stream);
    assert_matches_serial(&mut decoder, 193, &stream);
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
}

// oracle: mutant treating a poisoned lease as permanently busy.
#[test]
fn a_panic_during_startup_leaves_the_next_batch_eligible() {
    use core::panic::AssertUnwindSafe;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let attempts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&attempts);
    let executor = ironrdp_client::__test_progressive_start(move || {
        assert_ne!(
            count.fetch_add(1, Ordering::Relaxed),
            0,
            "simulate a panic while holding the lease"
        );
        Ok(())
    });
    let mut decoder = ProgressiveDecoder::with_executor(executor);
    let stream = frame(32);
    assert!(
        std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _ = decoder.decode_bitmap(1, 0, 1024, 832, &stream);
        }))
        .is_err()
    );
    assert_matches_serial(&mut decoder, 32, &stream);
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
}
