// The threads of a walk with threads. This file decides how many the walk
// starts and may grow to, and which processors they keep to. It also holds
// the thread that adds workers while they wait on storage.

use std::num::NonZero;
use std::thread::{self, Scope};
use std::time::{Duration, Instant};

use super::pool::WorkerPool;
use super::{WalkOptions, reader, scan};

// Only Linux measures what the process uses, and only Linux pins a thread.
// The `tarseer_portable_reader` cfg builds what every other platform gets.
cfg_select! {
    all(target_os = "linux", not(tarseer_portable_reader)) => {
        mod linux;
        use linux::{ProcessUsage, pin_thread};
    }
    _ => {
        /// What the process has used. This platform does not measure it, so
        /// no value of this type exists.
        enum ProcessUsage {}

        impl ProcessUsage {
            fn start() -> Option<Self> {
                None
            }

            fn cpu_time(&self) -> Duration {
                match *self {}
            }

            fn bytes_read(&mut self) -> Option<u64> {
                match *self {}
            }
        }

        /// Does nothing on this platform.
        fn pin_thread(_worker: usize) {}
    }
}

// How many times `WalkOptions::threads` a walk grows to, unless
// `WalkOptions::max_threads` says.
const DEFAULT_GROWTH: usize = 4;
// How often the walk measures whether its workers wait on storage.
const MEASURED_EVERY: Duration = Duration::from_millis(2);
// The share of its processors' time that a process stays below while it waits
// on storage it read from.
const BUSY_WHILE_READING: f64 = 0.9;
// The same share for a process that read nothing from local storage, as on a
// remote filesystem.
const BUSY_WITHOUT_READING: f64 = 0.5;
// The descriptors each walk thread is taken to have open at once, besides the
// directories that jobs hold.
const HANDLES_PER_THREAD: usize = 4;
// The descriptors the rest of the process is taken to have open.
const OTHER_HANDLES: usize = 64;

// The most threads a walk with threads runs.
fn most_threads(options: &WalkOptions<'_>) -> usize {
    match options.max_threads {
        Some(most) => most.max(options.threads),
        None => options.threads.saturating_mul(DEFAULT_GROWTH),
    }
}

/// Makes the process's table of descriptors large enough for a walk with
/// `options`.
///
/// Call it before any thread starts that runs during the walk, an encoder's
/// included. On Linux, a process with threads waits for an RCU grace period
/// each time the table grows.
pub(crate) fn reserve_walk_handles(options: &WalkOptions<'_>) {
    let threads = most_threads(options);
    reader::reserve_handles(
        HANDLES_PER_THREAD
            .saturating_mul(threads)
            .saturating_add(scan::MAX_HELD_DIRECTORIES + OTHER_HANDLES),
    );
}

/// Starts the [`WalkOptions::threads`] workers of `pool`. On Linux it also
/// starts the thread that adds workers while they wait on storage.
pub(super) fn start_workers<'scope>(
    scope: &'scope Scope<'scope, '_>,
    options: &WalkOptions<'_>,
    pool: &'scope WorkerPool<'_>,
) {
    let threads = options.threads;
    let most = most_threads(options);
    let processors = thread::available_parallelism().map_or(1, NonZero::get);
    // With a worker for every processor, each keeps to one and finds its
    // caches as it left them. Walks of small directories gain most from that.
    // A walk with fewer workers shares the machine, and its workers stay free
    // to move away from a busy processor.
    let pinned = threads >= processors;
    for worker in 0..threads {
        scope.spawn(move || {
            if pinned {
                pin_thread(worker);
            }
            pool.run_worker();
        });
    }
    if most > threads
        && let Some(usage) = ProcessUsage::start()
    {
        scope.spawn(move || {
            add_workers_while_blocked(scope, pool, usage, threads, most, processors);
        });
    }
}

// Adds workers to `pool`, which has `workers` and may have `most`. It adds
// some each time scans are queued, no worker is idle, and the workers waited
// on storage since the last measurement. Returns when the pool is closed.
fn add_workers_while_blocked<'scope>(
    scope: &'scope Scope<'scope, '_>,
    pool: &'scope WorkerPool<'_>,
    mut usage: ProcessUsage,
    mut workers: usize,
    most: usize,
    processors: usize,
) {
    let (mut last, mut last_cpu, mut last_read) =
        (Instant::now(), usage.cpu_time(), usage.bytes_read());
    while let Some(short) = pool.short_of_workers_after(MEASURED_EVERY) {
        let (now, cpu, read) = (Instant::now(), usage.cpu_time(), usage.bytes_read());
        let waited = waited_on_storage(
            cpu.saturating_sub(last_cpu),
            now.duration_since(last),
            read.zip(last_read).is_some_and(|(now, was)| now > was),
            workers.min(processors),
        );
        (last, last_cpu, last_read) = (now, cpu, read);
        if short && waited && workers < most {
            // Half as many again each time, and at least one.
            let added = (workers / 2).clamp(1, most - workers);
            for _ in 0..added {
                scope.spawn(|| pool.run_worker());
            }
            workers += added;
        }
    }
}

// Whether the threads of a process waited on storage over a stretch of
// `elapsed`. They used `cpu` of CPU time between them and had `processors`
// processors to run on. `read` says whether the process read from storage in
// that time.
//
// A process that read from storage waited on it, unless its threads used
// nearly all of their processors' time. One that read nothing waited if it
// used less than half of that time: a walk of a remote filesystem reads
// nothing from local storage. A walk of a cached tree uses its processors
// fully and reads nothing, so it did not wait.
fn waited_on_storage(cpu: Duration, elapsed: Duration, read: bool, processors: usize) -> bool {
    #[allow(clippy::cast_precision_loss)]
    let processors = processors as f64;
    let busy = cpu.as_secs_f64() / elapsed.as_secs_f64();
    (read && busy < BUSY_WHILE_READING * processors) || busy < BUSY_WITHOUT_READING * processors
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::waited_on_storage;

    // Over 2 ms, eight processors give 16 ms of CPU time.
    fn waited(cpu_millis: u64, read: bool) -> bool {
        waited_on_storage(
            Duration::from_millis(cpu_millis),
            Duration::from_millis(2),
            read,
            8,
        )
    }

    #[test]
    fn threads_that_keep_their_processors_busy_do_not_wait_on_storage() {
        assert!(!waited(16, false));
        assert!(!waited(15, true));
    }

    #[test]
    fn threads_that_read_and_leave_a_tenth_of_their_processors_idle_wait_on_storage() {
        assert!(waited(14, true));
        assert!(!waited(14, false));
    }

    #[test]
    fn threads_that_use_under_half_of_their_processors_wait_whatever_they_read() {
        assert!(waited(7, false));
        assert!(!waited(9, false));
    }

    #[test]
    fn a_stretch_of_no_time_is_not_one_of_waiting() {
        assert!(!waited_on_storage(Duration::ZERO, Duration::ZERO, true, 8));
    }
}
