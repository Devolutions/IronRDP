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

fn frame(count: usize) -> Vec<u8> {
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
#[case(1)]
#[case(31)]
#[case(32)]
#[case(33)]
#[case(192)]
#[case(193)]
fn worker_tiles_match_serial_decoding(#[case] count: usize) {
    let stream = frame(count);
    let expected = ProgressiveDecoder::new()
        .decode_bitmap(1, 0, 1024, 832, &stream)
        .unwrap();
    let actual = ProgressiveDecoder::with_executor(ironrdp_client::__test_progressive_executor())
        .decode_bitmap(1, 0, 1024, 832, &stream)
        .unwrap();

    assert_eq!(expected.len(), count);
    assert_eq!(actual.len(), count);
    if 1 < count {
        assert_ne!(expected[0].pixels, expected[1].pixels);
    }
    for (tile, reference) in actual.iter().zip(expected) {
        assert_eq!((tile.x_idx, tile.y_idx), (reference.x_idx, reference.y_idx));
        assert_eq!(tile.update_rectangles, reference.update_rectangles);
        assert_eq!(tile.pixels, reference.pixels);
    }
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
        sender.send(tiles.len()).unwrap();
    });

    // Use a timeout only to break a deadlock.
    // Release the lease before joining even when decoding blocked.
    let completed = receiver.recv_timeout(Duration::from_secs(5));
    drop(lease);
    other.join().unwrap();
    assert_eq!(completed, Ok(193));
}
