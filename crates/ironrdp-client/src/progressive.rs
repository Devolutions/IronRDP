//! Decode distinct Progressive tiles concurrently without queueing behind another session.

use core::time::Duration;
use std::sync::{Mutex, MutexGuard, TryLockError};

use ironrdp_graphics::progressive::{TileExecutor, TileJob};
use rayon_core::{ThreadPool, ThreadPoolBuildError, ThreadPoolBuilder};
use tokio::time::Instant;

// Keep small updates on the caller.
// Limit how long one session can hold the workers between batches.
const MIN_TILES: usize = 32;
const MAX_BATCH: usize = 192;
const START_RETRY: Duration = Duration::from_secs(30);

pub(crate) struct TileWorkers;

#[derive(Default)]
struct Pool {
    threads: Option<ThreadPool>,
    retry_at: Option<Instant>,
}

static WORKERS: Mutex<Pool> = Mutex::new(Pool {
    threads: None,
    retry_at: None,
});

fn try_lease(workers: &Mutex<Pool>) -> Option<MutexGuard<'_, Pool>> {
    match workers.try_lock() {
        Ok(lease) => {
            #[cfg(feature = "__test")]
            LEASES.set(LEASES.get() + 1);
            Some(lease)
        }
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Poisoned(error)) => {
            // Tile state belongs to the decoder and the scope joins every job before unwinding.
            // The lease protects only the pool, so the next batch can use it again.
            workers.clear_poison();
            Some(error.into_inner())
        }
    }
}

impl Pool {
    fn get(&mut self, start: impl FnOnce() -> Result<Option<ThreadPool>, ThreadPoolBuildError>) -> Option<&ThreadPool> {
        if self.threads.is_none() && self.retry_at.is_none_or(|deadline| Instant::now() >= deadline) {
            self.threads = start().unwrap_or_else(|error| {
                tracing::warn!(%error, "Failed to start Progressive workers, decoding on the session thread");
                None
            });
            self.retry_at = self.threads.is_none().then(|| Instant::now() + START_RETRY);
        }
        self.threads.as_ref()
    }
}

fn run_batches<'a>(
    jobs: &mut [TileJob<'a>],
    run: impl Fn(&mut TileJob<'a>) + Sync,
    workers: &Mutex<Pool>,
    start: impl Fn() -> Result<Option<ThreadPool>, ThreadPoolBuildError>,
) {
    let run = &run;
    if jobs.len() < MIN_TILES {
        jobs.iter_mut().for_each(run);
        return;
    }

    // Spread jobs evenly so the last batch also has work for every thread.
    let batches = jobs.len().div_ceil(MAX_BATCH);
    let batch_size = jobs.len().div_ceil(batches);
    for batch in jobs.chunks_mut(batch_size) {
        // Take the lease before starting threads so a second session can continue locally.
        #[cfg(feature = "__test")]
        if core::ptr::eq(workers, &WORKERS) {
            SHARED_JOBS.set(SHARED_JOBS.get() + batch.len());
        }
        let mut lease = try_lease(workers);
        let Some(pool) = lease.as_mut().and_then(|state| state.get(&start)) else {
            drop(lease);
            batch.iter_mut().for_each(run);
            continue;
        };

        let chunk_size = batch.len().div_ceil(pool.current_num_threads() + 1);
        let (local, rest) = batch.split_at_mut(chunk_size);
        pool.in_place_scope(|scope| {
            for chunk in rest.chunks_mut(chunk_size) {
                scope.spawn(move |_| chunk.iter_mut().for_each(run));
            }
            local.iter_mut().for_each(run);
        });
    }
}

// Count successful uncontended locks separately from jobs offered to the shared
// pool. Those jobs can fall back to the caller when workers are busy.
#[cfg(feature = "__test")]
std::thread_local! {
    pub(super) static LEASES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    pub(crate) static SHARED_JOBS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

pub(super) fn build_pool(cores: usize) -> Result<Option<ThreadPool>, ThreadPoolBuildError> {
    if cores < 2 {
        return Ok(None);
    }
    ThreadPoolBuilder::new()
        .num_threads((cores - 1).min(2))
        .thread_name(|index| format!("rdp-tile-{index}"))
        .build()
        .map(Some)
}

impl TileExecutor for TileWorkers {
    fn run(&self, jobs: &mut [TileJob<'_>]) {
        run_batches(jobs, TileJob::run, &WORKERS, || {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            build_pool(cores)
        });
    }
}

#[cfg(feature = "__test")]
pub(super) fn hold_workers() -> impl Drop {
    WORKERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(feature = "__test")]
pub(super) fn with_hooks(
    before_start: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
    after_tile: impl Fn() + Send + Sync + 'static,
) -> Box<dyn TileExecutor> {
    struct Isolated<F, G> {
        pool: Mutex<Pool>,
        before_start: F,
        after_tile: G,
    }

    impl<F: Fn() -> std::io::Result<()> + Send + Sync, G: Fn() + Send + Sync> TileExecutor for Isolated<F, G> {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            let run = |job: &mut TileJob<'_>| {
                job.run();
                (self.after_tile)();
            };
            run_batches(jobs, run, &self.pool, || {
                ThreadPoolBuilder::new()
                    .num_threads(1)
                    .spawn_handler(|worker| {
                        (self.before_start)()?;
                        std::thread::Builder::new().spawn(move || worker.run())?;
                        Ok(())
                    })
                    .build()
                    .map(Some)
            });
        }
    }

    Box::new(Isolated {
        pool: Mutex::new(Pool::default()),
        before_start,
        after_tile,
    })
}
