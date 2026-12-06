use core::hint::black_box;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use criterion::{BenchmarkId, Criterion, Throughput};
use ironrdp::graphics::progressive::{
    COEFFICIENTS_PER_COMPONENT, TILE_DIM, TileExecutor, TileJob, encode_first_pass, rgba_to_ycbcr,
};
use ironrdp::pdu::codecs::rfx::RfxRectangle;
use ironrdp::pdu::codecs::rfx::progressive::{
    ComponentCodecQuant, ProgressiveBlock, ProgressiveCodecQuant, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu,
    ProgressiveRegion, ProgressiveSyncPdu, ProgressiveTile, TileFirst, encode_progressive_stream,
};
use rfx_decode_fixtures::{Pattern, render};

const WIDTH: u16 = 4064;
const HEIGHT: u16 = 2636;
const PARTIAL_TILES: usize = 857;
const FULL_TILES: usize = 2688;

struct SendJobPtr(NonNull<TileJob<'static>>);

// SAFETY: `ThreadPoolExecutor::run` blocks until every worker finishes touching
// the slice before returning, and each worker claims distinct tile indices.
unsafe impl Send for SendJobPtr {}
// SAFETY: `TileJob` indices are handed out disjointly via `next.fetch_add`.
unsafe impl Sync for SendJobPtr {}

struct Batch {
    ptr: SendJobPtr,
    len: usize,
    next: AtomicUsize,
    remaining: AtomicUsize,
    done: Arc<(Mutex<bool>, Condvar)>,
}

struct PoolState {
    epoch: usize,
    shutdown: bool,
    batch: Option<Arc<Batch>>,
}

struct ThreadPoolExecutor {
    shared: Arc<(Mutex<PoolState>, Condvar)>,
    workers: Vec<JoinHandle<()>>,
}

impl ThreadPoolExecutor {
    fn new(threads: usize) -> Self {
        let worker_count = threads.saturating_sub(1);
        let shared = Arc::new((
            Mutex::new(PoolState {
                epoch: 0,
                shutdown: false,
                batch: None,
            }),
            Condvar::new(),
        ));
        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let shared = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name(format!("prog-bench-{idx}"))
                .spawn(move || worker_loop(&shared))
                .expect("spawn progressive bench worker");
            workers.push(handle);
        }
        Self { shared, workers }
    }
}

impl Drop for ThreadPoolExecutor {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut state = lock.lock().expect("pool lock");
            state.shutdown = true;
            state.batch = None;
            cv.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(shared: &(Mutex<PoolState>, Condvar)) {
    let (lock, cv) = shared;
    let mut seen_epoch = 0usize;
    loop {
        let batch = {
            let mut state = lock.lock().expect("pool lock");
            while state.epoch == seen_epoch && !state.shutdown {
                state = cv.wait(state).expect("pool wait");
            }
            if state.shutdown {
                return;
            }
            seen_epoch = state.epoch;
            state.batch.as_ref().map(Arc::clone)
        };
        if let Some(batch) = batch {
            run_batch(&batch);
        }
    }
}

fn run_batch(batch: &Batch) {
    let mut processed = 0usize;
    loop {
        let idx = batch.next.fetch_add(1, Ordering::Relaxed);
        if idx >= batch.len {
            break;
        }
        // SAFETY: `idx < batch.len`, so `add(idx)` points within the `jobs` slice.
        let slot = unsafe { batch.ptr.0.as_ptr().add(idx) };
        // SAFETY: `fetch_add` assigns each index to at most one thread, so the mutable
        // reference is unique and outlived by `ThreadPoolExecutor::run`.
        let job = unsafe { &mut *slot };
        job.run();
        processed += 1;
    }
    if processed > 0 && batch.remaining.fetch_sub(processed, Ordering::AcqRel) == processed {
        let (done_lock, done_cv) = &*batch.done;
        let mut done = done_lock.lock().expect("done lock");
        *done = true;
        done_cv.notify_one();
    }
}

impl TileExecutor for ThreadPoolExecutor {
    fn run(&self, jobs: &mut [TileJob<'_>]) {
        let len = jobs.len();
        if len == 0 {
            return;
        }
        if self.workers.is_empty() || len == 1 {
            for job in jobs {
                job.run();
            }
            return;
        }

        let ptr = NonNull::from(&mut jobs[0]).cast::<TileJob<'static>>();
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let batch = Arc::new(Batch {
            ptr: SendJobPtr(ptr),
            len,
            next: AtomicUsize::new(0),
            remaining: AtomicUsize::new(len),
            done: Arc::clone(&done),
        });

        {
            let (lock, cv) = &*self.shared;
            let mut state = lock.lock().expect("pool lock");
            state.epoch = state.epoch.wrapping_add(1);
            state.batch = Some(Arc::clone(&batch));
            cv.notify_all();
        }

        run_batch(&batch);

        {
            let (done_lock, done_cv) = &*done;
            let mut is_done = done_lock.lock().expect("done lock");
            while !*is_done {
                is_done = done_cv.wait(is_done).expect("done wait");
            }
        }

        let (lock, _) = &*self.shared;
        let mut state = lock.lock().expect("pool lock");
        state.batch = None;
    }
}

#[expect(clippy::similar_names, reason = "cb and cr are the YCbCr component names")]
fn encode_progressive_frame(pattern: Pattern, tile_count: usize, use_reduce_extrapolate: bool) -> Vec<u8> {
    let w = usize::from(WIDTH);
    let h = usize::from(HEIGHT);
    let image = render(pattern, w, h);
    let stride = w * 4;
    let tiles_x = w.div_ceil(usize::from(TILE_DIM));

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
    let mut tile_rgba = [0u8; 64 * 64 * 4];

    let mut encoded_components = Vec::with_capacity(tile_count);
    for idx in 0..tile_count {
        let tx = idx % tiles_x;
        let ty = idx / tiles_x;
        let x0 = tx * 64;
        let y0 = ty * 64;
        let copy_w = (w - x0).min(64);
        let copy_h = (h - y0).min(64);

        tile_rgba.fill(0);
        for row in 0..copy_h {
            let src_off = (y0 + row) * stride + x0 * 4;
            let dst_off = row * 64 * 4;
            tile_rgba[dst_off..dst_off + copy_w * 4].copy_from_slice(&image[src_off..src_off + copy_w * 4]);
        }
        rgba_to_ycbcr(&tile_rgba, &mut y_comp, &mut cb_comp, &mut cr_comp);

        let mut y_buf = vec![0u8; 8192];
        let mut cb_buf = vec![0u8; 8192];
        let mut cr_buf = vec![0u8; 8192];
        let y_len = encode_first_pass(
            &mut y_comp,
            &mut y_buf,
            &base_quant,
            &prog_quant,
            use_reduce_extrapolate,
        )
        .expect("encode Y");
        let cb_len = encode_first_pass(
            &mut cb_comp,
            &mut cb_buf,
            &base_quant,
            &prog_quant,
            use_reduce_extrapolate,
        )
        .expect("encode Cb");
        let cr_len = encode_first_pass(
            &mut cr_comp,
            &mut cr_buf,
            &base_quant,
            &prog_quant,
            use_reduce_extrapolate,
        )
        .expect("encode Cr");
        y_buf.truncate(y_len);
        cb_buf.truncate(cb_len);
        cr_buf.truncate(cr_len);

        encoded_components.push((
            u16::try_from(tx).expect("tx fits u16"),
            u16::try_from(ty).expect("ty fits u16"),
            y_buf,
            cb_buf,
            cr_buf,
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
            tile_size: 0x40,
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
            flags: u8::from(use_reduce_extrapolate),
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
        let pixels = u64::try_from(tile_count).expect("tile count fits u64") * 64 * 64;
        group.throughput(Throughput::Elements(pixels));

        for pattern in [Pattern::Gradient, Pattern::Desktop, Pattern::Text] {
            let stream = encode_progressive_frame(pattern, tile_count, true);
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
                let mut par_decoder = ironrdp::graphics::progressive::ProgressiveDecoder::with_executor(Box::new(
                    ThreadPoolExecutor::new(threads),
                ));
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
