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
        Ok(lease) => Some(lease),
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

fn run_batches(
    jobs: &mut [TileJob<'_>],
    workers: &Mutex<Pool>,
    start: impl Fn() -> Result<Option<ThreadPool>, ThreadPoolBuildError>,
) {
    if jobs.len() < MIN_TILES {
        jobs.iter_mut().for_each(TileJob::run);
        return;
    }

    // Spread jobs evenly so the last batch also has work for every thread.
    let batches = jobs.len().div_ceil(MAX_BATCH);
    let batch_size = jobs.len().div_ceil(batches);
    for batch in jobs.chunks_mut(batch_size) {
        // Take the lease before starting threads so a second session can continue locally.
        let mut lease = try_lease(workers);
        let Some(pool) = lease.as_mut().and_then(|state| state.get(&start)) else {
            drop(lease);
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

// The decoder hands jobs to the executor synchronously on the session thread.
// Keep the probe independent of other tests and of the number of available CPUs.
#[cfg(feature = "__test")]
std::thread_local! {
    pub(crate) static SUBMITTED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

impl TileExecutor for TileWorkers {
    fn run(&self, jobs: &mut [TileJob<'_>]) {
        #[cfg(feature = "__test")]
        SUBMITTED.set(SUBMITTED.get() + jobs.len());

        run_batches(jobs, &WORKERS, || {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            if cores < 2 {
                return Ok(None);
            }
            ThreadPoolBuilder::new()
                .num_threads((cores - 1).min(2))
                .thread_name(|index| format!("rdp-tile-{index}"))
                .build()
                .map(Some)
        });
    }
}

#[cfg(feature = "__test")]
pub(super) fn hold_workers() -> impl Drop {
    WORKERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(feature = "__test")]
pub(super) fn with_start_hook(
    before_start: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
) -> Box<dyn TileExecutor> {
    struct Isolated<F> {
        pool: Mutex<Pool>,
        before_start: F,
    }

    impl<F: Fn() -> std::io::Result<()> + Send + Sync> TileExecutor for Isolated<F> {
        fn run(&self, jobs: &mut [TileJob<'_>]) {
            run_batches(jobs, &self.pool, || {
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
    })
}
