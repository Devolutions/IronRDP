//! Decode distinct Progressive tiles concurrently without queueing behind another session.

use std::sync::{Mutex, OnceLock};

use ironrdp_graphics::progressive::{TileExecutor, TileJob};
use rayon_core::{ThreadPool, ThreadPoolBuilder};

// Keep small updates on the caller. Limit the time one session can hold
// the workers before others get another chance to use them.
const MIN_TILES: usize = 32;
const MAX_BATCH: usize = 192;

pub(crate) struct TileWorkers;

pub(super) static WORKERS: Mutex<()> = Mutex::new(());

fn worker_pool() -> Option<&'static ThreadPool> {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().ok()?.get();
        if cores < 2 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads((cores - 1).min(2))
            .thread_name(|index| format!("rdp-tile-{index}"))
            .build()
            .ok()
    })
    .as_ref()
}

impl TileExecutor for TileWorkers {
    fn run(&self, jobs: &mut [TileJob<'_>]) {
        if jobs.len() < MIN_TILES {
            jobs.iter_mut().for_each(TileJob::run);
            return;
        }

        // Spread jobs evenly so the last batch also has work for every thread.
        let batches = jobs.len().div_ceil(MAX_BATCH);
        let batch_size = jobs.len().div_ceil(batches);
        for batch in jobs.chunks_mut(batch_size) {
            // Take the lease before initializing the pool so a second
            // session need not wait for worker threads to start.
            let Ok(_lease) = WORKERS.try_lock() else {
                batch.iter_mut().for_each(TileJob::run);
                continue;
            };

            // UNTESTED: hosts that cannot start worker threads still need a complete frame.
            // Check this path by forcing ThreadPoolBuilder::build to fail on a large region.
            let Some(pool) = worker_pool() else {
                batch.iter_mut().for_each(TileJob::run);
                continue;
            };

            let chunk_size = batch.len().div_ceil(pool.current_num_threads() + 1);
            let (local, rest) = batch.split_at_mut(chunk_size);
            pool.in_place_scope(|scope| {
                for chunk in rest.chunks_mut(chunk_size) {
                    scope.spawn(move |_| chunk.iter_mut().for_each(TileJob::run));
                }
                local.iter_mut().for_each(TileJob::run);
            });
        }
    }
}
