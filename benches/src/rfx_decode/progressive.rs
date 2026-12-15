use core::hint::black_box;
use core::time::Duration;
use std::thread;

use criterion::{BenchmarkId, Criterion, Throughput};
use ironrdp::graphics::progressive::{
    COEFFICIENTS_PER_COMPONENT, TILE_BYTES_PER_PIXEL, TILE_DIM, TileExecutor, TileJob, encode_first_pass, rgba_to_ycbcr,
};
use ironrdp::pdu::codecs::rfx::RfxRectangle;
use ironrdp::pdu::codecs::rfx::progressive::{
    ComponentCodecQuant, FLAG_DWT_REDUCE_EXTRAPOLATE, ProgressiveBlock, ProgressiveCodecQuant,
    ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu, ProgressiveRegion, ProgressiveSyncPdu, ProgressiveTile,
    TileFirst, encode_progressive_stream,
};
use rfx_decode_fixtures::{Pattern, render};

const WIDTH: u16 = 4064;
const HEIGHT: u16 = 2636;
const PARTIAL_TILES: usize = 857;
const FULL_TILES: usize = 2688;

struct ScopedChunkExecutor {
    threads: usize,
}

impl TileExecutor for ScopedChunkExecutor {
    fn run(&self, jobs: &mut [TileJob<'_>]) {
        let chunk_size = jobs.len().div_ceil(self.threads.max(1));
        if chunk_size == 0 {
            return;
        }
        thread::scope(|scope| {
            for chunk in jobs.chunks_mut(chunk_size) {
                scope.spawn(move || {
                    for job in chunk {
                        job.run();
                    }
                });
            }
        });
    }
}

#[expect(clippy::similar_names, reason = "cb and cr are the YCbCr component names")]
fn encode_progressive_frame(pattern: Pattern, tile_count: usize) -> Vec<u8> {
    let w = usize::from(WIDTH);
    let h = usize::from(HEIGHT);
    let image = render(pattern, w, h);
    let stride = w * TILE_BYTES_PER_PIXEL;
    let tile_dim = usize::from(TILE_DIM);
    let tiles_x = w.div_ceil(tile_dim);

    let base_quant = ComponentCodecQuant {
        ll3: 6,
        hl3: 6,
        lh3: 6,
        hh3: 6,
        hl2: 6,
        lh2: 6,
        hh2: 6,
        hl1: 6,
        lh1: 6,
        hh1: 6,
    };
    let prog_quant = ComponentCodecQuant::LOSSLESS;

    let mut y_comp = [0i16; COEFFICIENTS_PER_COMPONENT];
    let mut cb_comp = [0i16; COEFFICIENTS_PER_COMPONENT];
    let mut cr_comp = [0i16; COEFFICIENTS_PER_COMPONENT];
    let mut tile_rgba = vec![0u8; tile_dim * tile_dim * TILE_BYTES_PER_PIXEL];
    let mut y_buf = vec![0u8; COEFFICIENTS_PER_COMPONENT * 2];
    let mut cb_buf = vec![0u8; COEFFICIENTS_PER_COMPONENT * 2];
    let mut cr_buf = vec![0u8; COEFFICIENTS_PER_COMPONENT * 2];

    let mut encoded_components = Vec::with_capacity(tile_count);
    for idx in 0..tile_count {
        let tx = idx % tiles_x;
        let ty = idx / tiles_x;
        let x0 = tx * tile_dim;
        let y0 = ty * tile_dim;
        let copy_w = (w - x0).min(tile_dim);
        let copy_h = (h - y0).min(tile_dim);
        let row_bytes = copy_w * TILE_BYTES_PER_PIXEL;

        tile_rgba.fill(0);
        for row in 0..copy_h {
            let src_off = (y0 + row) * stride + x0 * TILE_BYTES_PER_PIXEL;
            let dst_off = row * tile_dim * TILE_BYTES_PER_PIXEL;
            tile_rgba[dst_off..dst_off + row_bytes].copy_from_slice(&image[src_off..src_off + row_bytes]);
        }
        rgba_to_ycbcr(&tile_rgba, &mut y_comp, &mut cb_comp, &mut cr_comp);

        let y_len = encode_first_pass(&mut y_comp, &mut y_buf, &base_quant, &prog_quant, true).expect("encode Y");
        let cb_len = encode_first_pass(&mut cb_comp, &mut cb_buf, &base_quant, &prog_quant, true).expect("encode Cb");
        let cr_len = encode_first_pass(&mut cr_comp, &mut cr_buf, &base_quant, &prog_quant, true).expect("encode Cr");

        encoded_components.push((
            u16::try_from(tx).expect("tx fits u16"),
            u16::try_from(ty).expect("ty fits u16"),
            y_buf[..y_len].to_vec(),
            cb_buf[..cb_len].to_vec(),
            cr_buf[..cr_len].to_vec(),
        ));
    }

    let tiles: Vec<ProgressiveTile<'_>> = encoded_components
        .iter()
        .map(|(tx, ty, y_data, cb_data, cr_data)| {
            ProgressiveTile::First(TileFirst {
                quant_idx_y: 0,
                quant_idx_cb: 0,
                quant_idx_cr: 0,
                x_idx: *tx,
                y_idx: *ty,
                flags: 0,
                quality: 0,
                y_data,
                cb_data,
                cr_data,
                tail_data: &[],
            })
        })
        .collect();

    encode_progressive_stream(&[
        ProgressiveBlock::Sync(ProgressiveSyncPdu),
        ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
            frame_index: 0,
            region_count: 1,
        }),
        ProgressiveBlock::Region(ProgressiveRegion {
            tile_size: u8::try_from(TILE_DIM).expect("TILE_DIM fits u8"),
            rects: vec![RfxRectangle {
                x: 0,
                y: 0,
                width: WIDTH,
                height: HEIGHT,
            }],
            quant_vals: vec![base_quant],
            quant_prog_vals: vec![ProgressiveCodecQuant {
                quality: 0,
                y_quant: prog_quant,
                cb_quant: prog_quant,
                cr_quant: prog_quant,
            }],
            flags: FLAG_DWT_REDUCE_EXTRAPOLATE,
            tiles,
        }),
        ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
    ])
    .expect("encode progressive stream")
}

/// Progressive 4064x2636 decode across 857-tile partial frames and 2688-tile full frames.
pub(crate) fn progressive(c: &mut Criterion) {
    let mut group = c.benchmark_group("progressive");
    group
        .sample_size(20)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));

    for (label, tile_count) in [("857_tiles", PARTIAL_TILES), ("2688_tiles", FULL_TILES)] {
        let pixels =
            u64::try_from(tile_count).expect("tile count fits u64") * u64::from(TILE_DIM) * u64::from(TILE_DIM);
        group.throughput(Throughput::Elements(pixels));

        for pattern in [Pattern::Gradient, Pattern::Desktop, Pattern::Text] {
            let stream = encode_progressive_frame(pattern, tile_count);
            let name = format!("{label}/{}", pattern.name());

            let mut seq_decoder = ironrdp::graphics::progressive::ProgressiveDecoder::new();
            group.bench_function(BenchmarkId::new(&name, "in_order"), |b| {
                b.iter(|| {
                    let tiles = seq_decoder
                        .decode_bitmap(1, 0, WIDTH, HEIGHT, &stream)
                        .expect("decode progressive");
                    black_box(tiles);
                })
            });

            for threads in [2usize, 4, 8] {
                let mut par_decoder =
                    ironrdp::graphics::progressive::ProgressiveDecoder::with_executor(Box::new(ScopedChunkExecutor {
                        threads,
                    }));
                group.bench_function(BenchmarkId::new(&name, format!("{threads}_threads")), |b| {
                    b.iter(|| {
                        let tiles = par_decoder
                            .decode_bitmap(1, 0, WIDTH, HEIGHT, &stream)
                            .expect("decode progressive");
                        black_box(tiles);
                    })
                });
            }
        }
    }

    group.finish();
}
