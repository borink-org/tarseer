// What Linux tells the walk about its process, and pinning a thread.

use std::time::Duration;

use rustix::fd::OwnedFd;
use rustix::fs::{Mode, OFlags};
use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
use rustix::time::{ClockId, clock_gettime};

// The bytes of `/proc/self/io` that are read. Its seven counters fit.
const IO_TEXT: usize = 512;

/// What the process has used so far: CPU time over all its threads, and bytes
/// read from storage.
pub struct ProcessUsage {
    // `/proc/self/io`, if the process may read it.
    io: Option<OwnedFd>,
    text: Vec<u8>,
}

impl ProcessUsage {
    /// Starts measuring. Returns `None` on a platform that does not measure,
    /// which Linux is not.
    #[allow(clippy::unnecessary_wraps)]
    pub fn start() -> Option<Self> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC;
        Some(Self {
            io: rustix::fs::open("/proc/self/io", flags, Mode::empty()).ok(),
            text: vec![0; IO_TEXT],
        })
    }

    /// The CPU time the process has used, over all its threads.
    // The other platforms' stand-in takes `self` too.
    #[allow(clippy::unused_self)]
    pub fn cpu_time(&self) -> Duration {
        let time = clock_gettime(ClockId::ProcessCPUTime);
        Duration::new(
            u64::try_from(time.tv_sec).unwrap_or(0),
            u32::try_from(time.tv_nsec).unwrap_or(0),
        )
    }

    /// The bytes the process has read from storage, if the kernel says.
    pub fn bytes_read(&mut self) -> Option<u64> {
        let io = self.io.as_ref()?;
        let read = rustix::io::pread(io, &mut self.text, 0).ok()?;
        let text = std::str::from_utf8(&self.text[..read]).ok()?;
        let line = text.lines().find(|line| line.starts_with("read_bytes:"))?;
        line["read_bytes:".len()..].trim().parse().ok()
    }
}

/// Keeps the calling thread on one of the processors the process may use:
/// the `worker`th, counted from the first again when they run out. What the
/// thread last used then stays in that processor's caches.
pub fn pin_thread(worker: usize) {
    let Ok(allowed) = sched_getaffinity(None) else {
        return;
    };
    let count = allowed.count() as usize;
    if count == 0 {
        return;
    }
    let Some(cpu) = (0..CpuSet::MAX_CPU)
        .filter(|&cpu| allowed.is_set(cpu))
        .nth(worker % count)
    else {
        return;
    };
    let mut one = CpuSet::new();
    one.set(cpu);
    // A thread that cannot be pinned walks all the same.
    let _ = sched_setaffinity(None, &one);
}
