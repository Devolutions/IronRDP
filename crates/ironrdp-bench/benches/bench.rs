#![expect(clippy::missing_panics_doc, reason = "panics in benches are allowed")]
#![allow(unused_crate_dependencies)] // Library and binary dependencies are not used by this target.

use core::num::{NonZeroU16, NonZeroUsize};

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use ironrdp_graphics::color_conversion::to_64x64_ycbcr_tile;
use ironrdp_graphics::zgfx::Decompressor;
use ironrdp_pdu::codecs::rfx;
use ironrdp_server::BitmapUpdate;
use ironrdp_server::bench::encoder::rfx::{rfx_enc, rfx_enc_tile};

pub fn rfx_enc_tile_bench(c: &mut Criterion) {
    const WIDTH: NonZeroU16 = NonZeroU16::new(64).expect("value is guaranteed to be non-zero");
    const HEIGHT: NonZeroU16 = NonZeroU16::new(64).expect("value is guaranteed to be non-zero");
    const STRIDE: NonZeroUsize = NonZeroUsize::new(64 * 4).expect("value is guaranteed to be non-zero");

    let quant = rfx::Quant::default();
    let algo = rfx::EntropyAlgorithm::Rlgr3;

    let bitmap = BitmapUpdate {
        x: 0,
        y: 0,
        width: WIDTH,
        height: HEIGHT,
        format: ironrdp_server::PixelFormat::ARgb32,
        data: vec![0; 64 * 64 * 4].into(),
        stride: STRIDE,
    };
    c.bench_function("rfx_enc_tile", |b| b.iter(|| rfx_enc_tile(&bitmap, &quant, algo, 0, 0)));
}

pub fn rfx_enc_bench(c: &mut Criterion) {
    const WIDTH: NonZeroU16 = NonZeroU16::new(2048).expect("value is guaranteed to be non-zero");
    const HEIGHT: NonZeroU16 = NonZeroU16::new(2048).expect("value is guaranteed to be non-zero");
    // FIXME/QUESTION: It looks like we have a bug here, don't we? The stride value should be 2048 * 4.
    const STRIDE: NonZeroUsize = NonZeroUsize::new(64 * 4).expect("value is guaranteed to be non-zero");

    let quant = rfx::Quant::default();
    let algo = rfx::EntropyAlgorithm::Rlgr3;

    let bitmap = BitmapUpdate {
        x: 0,
        y: 0,
        width: WIDTH,
        height: HEIGHT,
        format: ironrdp_server::PixelFormat::ARgb32,
        data: vec![0; 2048 * 2048 * 4].into(),
        stride: STRIDE,
    };
    c.bench_function("rfx_enc", |b| b.iter(|| rfx_enc(&bitmap, &quant, algo)));
}

pub fn to_ycbcr_bench(c: &mut Criterion) {
    const WIDTH: usize = 64;
    const HEIGHT: usize = 64;

    let input = vec![0; WIDTH * HEIGHT * 4];
    let stride = WIDTH * 4;
    let mut y = [0i16; WIDTH * HEIGHT];
    let mut cb = [0i16; WIDTH * HEIGHT];
    let mut cr = [0i16; WIDTH * HEIGHT];
    let format = ironrdp_graphics::image_processing::PixelFormat::ARgb32;

    c.bench_function("to_ycbcr", |b| {
        b.iter(|| {
            to_64x64_ycbcr_tile(
                &input,
                WIDTH.try_into().expect("can't panic"),
                HEIGHT.try_into().expect("can't panic"),
                stride.try_into().expect("can't panic"),
                format,
                &mut y,
                &mut cb,
                &mut cr,
            )
        })
    });
}

pub fn zgfx_decode_bench(c: &mut Criterion) {
    // Later PDUs reference earlier ones in this Windows graphics update.
    macro_rules! capture {
        ($name:literal) => {
            include_bytes!(concat!("../../ironrdp-graphics/src/zgfx/test_assets/", $name))
        };
    }
    let pdus: [(&[u8], &[u8]); 5] = [
        (capture!("encoded.0.bin"), capture!("decoded.0.bin")),
        (capture!("encoded.1.bin"), capture!("decoded.1.bin")),
        (capture!("encoded.2.bin"), capture!("decoded.2.bin")),
        (capture!("encoded.3.bin"), capture!("decoded.3.bin")),
        (capture!("encoded.4.bin"), capture!("decoded.4.bin")),
    ];

    let mut decoder = Decompressor::new();
    let mut out = Vec::new();
    let mut group = c.benchmark_group("zgfx_decode");
    let mut bytes = 0;
    for (encoded, expected) in pdus {
        out.clear();
        decoder.decompress(encoded, &mut out).expect("valid Windows capture");
        assert_eq!(out, expected);
        bytes += u64::try_from(out.len()).expect("capture length fits in u64");
    }
    group.throughput(Throughput::Bytes(bytes));
    group.bench_function("windows_egfx", |b| {
        b.iter(|| {
            for (encoded, _) in pdus {
                out.clear();
                decoder
                    .decompress(core::hint::black_box(encoded), &mut out)
                    .expect("valid Windows capture");
                core::hint::black_box(&out);
            }
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    rfx_enc_tile_bench,
    rfx_enc_bench,
    to_ycbcr_bench,
    zgfx_decode_bench
);
criterion_main!(benches);
