// Workers that read directories ahead of the walk, and build the parts from
// the cut lists it writes.
//
// A worker makes the queued scan that comes first in walk order. While every
// worker is busy it goes on into the subdirectories it finds, depth first, as
// the walk would. A subtree that it reads to its end, and that fits a part,
// becomes one `WalkUnit::Subtree`: the walk takes it in without visiting its rows.
// Where the worker stops, each directory it is inside of becomes a
// `WalkUnit::Scan`. The scans of the subdirectories it did not enter are queued
// for any worker. Every scan the walk will ask for has a `UnitSlot`, which the
// worker that makes the scan fills.
//
// The rows that have been read and not yet given to the sink are limited. See
// `RowLimit` for what the workers read at the limit.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use error_stack::{Report, ResultExt as _};

use super::assemble::CutList;
use super::cut::{UnitSource, WalkUnit};
use super::reader::ReaderScratch;
use super::scan::{
    AddedScan, DirectoryScan, LastScan, ScanBatch, ScanItem, ScanJob, ScanRows, Scanner,
    SpareRowBuffers, child_path, text_of,
};
use super::{WalkError, WalkOptions, estimate};
use crate::manifest::{EntryKind, TreePart};

// The entries after which a worker hands over what it read, where it would
// otherwise make another queued scan.
const HANDOVER_ENTRIES: usize = 2048;
// The most queued scans a worker makes before it hands over what it read.
const HANDOVER_SCANS: usize = 64;
// The estimate one row is taken to have, for the limit on rows held.
const ROW_BYTES: u64 = 64;
// The budgets whose rows may be held, as the walk without threads holds.
const BUDGETS_HELD: usize = 2;
// How long the walk sleeps before it looks at the cancel flag again.
const CANCEL_CHECKED_EVERY: Duration = Duration::from_millis(50);

/// A part that a worker built, or why it could not be built.
pub(super) type BuiltPart = Result<TreePart, Report<WalkError>>;

// A place in walk order. A directory's key has one number for each level
// below the root: `2p + 1` for the subdirectory at place `p` in its parent's
// listing. A later scan of a directory, from place `p` on, has the
// directory's key and `2p`, since it finds the subdirectories from there on.
// Keys compare as walk order does.
type WalkKey = Arc<[u32]>;

// The key of the subdirectory at `place` in the listing of the directory with
// key `parent`.
fn subdirectory_key(parent: &[u32], place: usize) -> WalkKey {
    key_with(parent, doubled(place) + 1)
}

// The key of the scan that starts at `start` in the listing of the directory
// with key `directory`.
fn later_scan_key(directory: &[u32], start: usize) -> WalkKey {
    key_with(directory, doubled(start))
}

fn key_with(key: &[u32], last: u32) -> WalkKey {
    key.iter().copied().chain([last]).collect()
}

fn doubled(place: usize) -> u32 {
    // A listing holds fewer than 2^31 entries: its names fit in 4 GiB.
    u32::try_from(place).expect("a place in a listing fits 31 bits") * 2
}

/// Where the unit of one queued scan ends up.
pub(super) struct UnitSlot {
    key: WalkKey,
    unit: Mutex<Option<WalkUnit>>,
}

impl UnitSlot {
    fn new(key: WalkKey) -> Arc<Self> {
        Arc::new(Self {
            key,
            unit: Mutex::new(None),
        })
    }

    fn take(&self) -> Option<WalkUnit> {
        self.unit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn fill(&self, unit: WalkUnit) {
        *self.unit.lock().unwrap_or_else(PoisonError::into_inner) = Some(unit);
    }
}

// What a queued scan reads.
#[derive(Clone, Copy)]
enum ScanOf {
    // The first listing window of the root.
    Root,
    // The first listing window of a directory below the root, whose subtree
    // may fit a part. `row` is the estimate of the directory's own row.
    Directory { row: u64 },
    // A later listing window of a directory.
    LaterWindow,
}

// A scan that waits for a worker, with the path of its directory.
struct QueuedScan {
    job: ScanJob,
    path: String,
    scan_of: ScanOf,
    slot: Arc<UnitSlot>,
}

/// What [`WorkerPool::wait_for`] ended with.
pub(super) enum Waited {
    /// The unit of the slot the walk waited for.
    Unit(WalkUnit),
    /// The next part.
    Part(BuiltPart),
    /// Neither came before the walk has to look at the cancel flag.
    Nothing,
}

// What a worker does next.
enum Assignment {
    // Build the part with this number from its cut list.
    Build(usize, CutList),
    // Make this queued scan, and read on from it.
    Read(QueuedScan),
}

// The limit on the rows that are read and not yet given to the sink.
struct RowLimit {
    // The most rows the workers read without regard to where the walk is.
    rows: usize,
    // How many more they read below the directory the walk measures.
    measuring_allowance: usize,
}

impl RowLimit {
    // Whether the queued scan with key `first` may be made while `held` rows
    // are held and the walk last waited for `awaited`.
    //
    // Below the limit any scan may be made. At the limit, the scan the walk
    // waits for may be made, however many rows are held: the walk cannot go
    // on without it. So may a scan below the outermost directory the walk
    // measures, for up to the allowance more. What the allowance adds is one
    // subtree, and no more than a part once the subtree is known to fit one.
    //
    // A scan below the directory the walk last waited for is not the scan it
    // waits for. The walk may be far from asking for it, while its sink keeps
    // a part.
    fn admits(&self, first: &[u32], held: usize, awaited: Option<&Awaited>) -> bool {
        if held < self.rows {
            return true;
        }
        awaited.is_some_and(|awaited| {
            *first == *awaited.key
                || (first.starts_with(&awaited.key[..awaited.measuring])
                    && held < self.rows + self.measuring_allowance)
        })
    }
}

// The slot the walk last waited for.
struct Awaited {
    key: WalkKey,
    // How many of the key's numbers are the key of the outermost directory
    // the walk was measuring then.
    measuring: usize,
}

// Whether the walk sleeps in `WorkerPool::wait_for`, and the slot it sleeps
// for, if any. It always sleeps for the next part as well.
#[derive(Default)]
enum WalkThread {
    #[default]
    Awake,
    Asleep {
        slot: Option<Arc<UnitSlot>>,
    },
}

#[derive(Default)]
struct State {
    // The scans to make. The first in walk order is made first.
    queue: BTreeMap<WalkKey, QueuedScan>,
    // The cut lists to build, each with the number of its part, and how many
    // the walk has cut.
    cut_lists: VecDeque<(usize, CutList)>,
    cut: usize,
    // The parts the walk has not taken yet, from the next one it takes on.
    // `None` keeps the place of a part that is not built yet. `taken` is how
    // many the walk has taken, which is the number of the first.
    built: VecDeque<Option<BuiltPart>>,
    taken: usize,
    awaited: Option<Awaited>,
    walk: WalkThread,
    idle: usize,
    // Workers between taking a queued scan and handing over what they read,
    // and those of them that wait for a descriptor.
    reading: usize,
    short_of_handles: usize,
    closed: bool,
    broken: bool,
}

impl State {
    // Keeps part `number` for the walk. Returns `true` if it is the next part
    // the walk takes.
    fn keep_built(&mut self, number: usize, built: BuiltPart) -> bool {
        let place = number - self.taken;
        if self.built.len() <= place {
            self.built.resize_with(place + 1, || None);
        }
        self.built[place] = Some(built);
        place == 0
    }

    // The next part, if it is built.
    fn take_built(&mut self) -> Option<BuiltPart> {
        let built = self.built.front_mut()?.take()?;
        self.built.pop_front();
        self.taken += 1;
        Some(built)
    }
}

/// The workers of one walk, and what they share with the walk.
pub(super) struct WorkerPool<'a> {
    scanner: &'a Scanner<'a>,
    budget: u64,
    row_limit: RowLimit,
    // The rows that are read and not yet given to the sink.
    rows_held: AtomicUsize,
    // How many workers wait for work, for a worker that does not hold the
    // lock. It may be a moment behind.
    idle: AtomicUsize,
    state: Mutex<State>,
    // What the workers, the walk and the thread that adds workers each sleep
    // on. The last is woken when the pool is closed.
    wake_workers: Condvar,
    wake_walk: Condvar,
    wake_adder: Condvar,
    spares: Arc<SpareRowBuffers>,
}

impl<'a> WorkerPool<'a> {
    pub fn new(scanner: &'a Scanner<'a>, options: &WalkOptions<'_>) -> Self {
        let budget_rows = usize::try_from(options.budget / ROW_BYTES)
            .unwrap_or(usize::MAX)
            .max(1);
        Self {
            scanner,
            budget: options.budget,
            row_limit: RowLimit {
                // On top of the budgets, what every worker may have read and
                // not handed over.
                rows: budget_rows
                    .saturating_mul(BUDGETS_HELD)
                    .saturating_add(options.threads.saturating_mul(HANDOVER_ENTRIES)),
                measuring_allowance: budget_rows,
            },
            rows_held: AtomicUsize::new(0),
            idle: AtomicUsize::new(0),
            state: Mutex::default(),
            wake_workers: Condvar::new(),
            wake_walk: Condvar::new(),
            wake_adder: Condvar::new(),
            spares: Arc::default(),
        }
    }

    // A poisoned lock is taken as it is. A panic elsewhere must not turn into
    // a second one here, least of all in a destructor.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sleep_until_woken<'s>(&self, state: MutexGuard<'s, State>) -> MutexGuard<'s, State> {
        self.wake_workers
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops the workers. Each returns once its current work is done.
    pub fn close(&self) {
        self.lock().closed = true;
        self.wake_workers.notify_all();
        self.wake_adder.notify_all();
    }

    /// Waits for `time`, or until the pool is closed. Returns whether scans
    /// are queued and no worker is idle to make them, or `None` once the pool
    /// is closed.
    pub fn short_of_workers_after(&self, time: Duration) -> Option<bool> {
        let mut state = self.lock();
        if !state.closed {
            state = self
                .wake_adder
                .wait_timeout(state, time)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if state.closed {
            return None;
        }
        Some(state.idle == 0 && !state.queue.is_empty())
    }

    /// Queues the first scan of the root, and returns its slot.
    pub fn queue_root(&self) -> Arc<UnitSlot> {
        let slot = UnitSlot::new(WalkKey::default());
        let root = QueuedScan {
            job: ScanJob::root(),
            path: String::new(),
            scan_of: ScanOf::Root,
            slot: Arc::clone(&slot),
        };
        self.lock().queue.insert(WalkKey::default(), root);
        self.wake_workers.notify_one();
        slot
    }

    /// Waits a while for `slot` to be filled, or for the next part to be
    /// built, and returns what came first. Called by the walk, which measures
    /// the directory at depth `measuring` and those below it.
    ///
    /// # Panics
    /// If a worker panicked.
    pub fn wait_for(&self, slot: Option<&Arc<UnitSlot>>, measuring: usize) -> Waited {
        let mut state = self.lock();
        for slept in [false, true] {
            if state.broken {
                drop(state);
                panic!("a thread of the walk panicked");
            }
            // Parts first, so that the sink has them as soon as it can.
            if let Some(built) = state.take_built() {
                return Waited::Part(built);
            }
            // A worker fills a slot before it takes this lock to say so.
            if let Some(unit) = slot.and_then(|slot| slot.take()) {
                return Waited::Unit(unit);
            }
            if slept {
                break;
            }
            if let Some(slot) = slot
                && state
                    .awaited
                    .as_ref()
                    .is_none_or(|awaited| awaited.key != slot.key)
            {
                state.awaited = Some(Awaited {
                    key: Arc::clone(&slot.key),
                    measuring: measuring.min(slot.key.len()),
                });
                // Workers that stopped at the limit may read for this slot.
                if state.idle > 0 && self.rows_held.load(Ordering::Relaxed) >= self.row_limit.rows {
                    self.wake_workers.notify_all();
                }
            }
            state.walk = WalkThread::Asleep {
                slot: slot.cloned(),
            };
            state = self
                .wake_walk
                .wait_timeout(state, CANCEL_CHECKED_EVERY)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            state.walk = WalkThread::Awake;
        }
        Waited::Nothing
    }

    /// Queues `cut_list` to be built into the next part.
    pub fn queue_part(&self, cut_list: CutList) {
        let mut state = self.lock();
        let number = state.cut;
        state.cut += 1;
        state.cut_lists.push_back((number, cut_list));
        let wake = state.idle > 0;
        drop(state);
        if wake {
            self.wake_workers.notify_one();
        }
    }

    /// The next part, if it is built.
    pub fn take_built(&self) -> Option<BuiltPart> {
        self.lock().take_built()
    }

    /// Records that the sink took a part of `rows` rows.
    pub fn rows_delivered(&self, rows: usize) {
        let before = self.rows_held.fetch_sub(rows, Ordering::Relaxed);
        // Rows that have gone make room for the workers to read more.
        if before >= self.row_limit.rows {
            self.wake_workers.notify_all();
        }
    }

    /// Runs one worker until the pool is closed.
    pub fn run_worker(&self) {
        let _broken = BreakOnPanic(self);
        let mut scratch = ReaderScratch::default();
        while let Some(assignment) = self.next_assignment() {
            match assignment {
                Assignment::Build(number, cut_list) => {
                    let built = cut_list.build_part().change_context(WalkError);
                    // The rows go before the lock is taken.
                    drop(cut_list);
                    let mut state = self.lock();
                    let next = state.keep_built(number, built);
                    let wake = next && matches!(state.walk, WalkThread::Asleep { .. });
                    drop(state);
                    if wake {
                        self.wake_walk.notify_one();
                    }
                }
                Assignment::Read(first) => {
                    let mut handover = Handover::new(&self.spares);
                    let mut next = Some(first);
                    let mut scans = 0;
                    while let Some(queued) = next.take() {
                        scans += 1;
                        let stopped = self.read_subtree(queued, &mut scratch, &mut handover);
                        if !stopped && handover.entries < HANDOVER_ENTRIES && scans < HANDOVER_SCANS
                        {
                            next = self.take_another_queued();
                        }
                    }
                    self.hand_over(handover);
                }
            }
        }
    }

    // Waits for work this worker may take, and takes it. Parts come first,
    // since they free rows.
    fn next_assignment(&self) -> Option<Assignment> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some((number, cut_list)) = state.cut_lists.pop_front() {
                return Some(Assignment::Build(number, cut_list));
            }
            if self.may_read_first_queued(&state)
                && let Some((_, queued)) = state.queue.pop_first()
            {
                state.reading += 1;
                return Some(Assignment::Read(queued));
            }
            state.idle += 1;
            self.idle.store(state.idle, Ordering::Relaxed);
            state = self.sleep_until_woken(state);
            state.idle -= 1;
            self.idle.store(state.idle, Ordering::Relaxed);
        }
    }

    // Whether a scan is queued that the limit on rows lets a worker make.
    fn may_read_first_queued(&self, state: &State) -> bool {
        let held = self.rows_held.load(Ordering::Relaxed);
        state
            .queue
            .first_key_value()
            .is_some_and(|(first, _)| self.row_limit.admits(first, held, state.awaited.as_ref()))
    }

    // Takes one more queued scan for a worker that has read little so far. It
    // takes none while a part waits to be built, or while the idle workers
    // could make every queued scan.
    fn take_another_queued(&self) -> Option<QueuedScan> {
        let mut state = self.lock();
        if state.closed
            || !state.cut_lists.is_empty()
            || state.queue.len() <= state.idle
            || !self.may_read_first_queued(&state)
        {
            return None;
        }
        state.queue.pop_first().map(|(_, queued)| queued)
    }

    // Whether a worker may go on into a subdirectory: nobody waits for work,
    // and the rows have room.
    fn may_enter_subdirectory(&self) -> bool {
        self.idle.load(Ordering::Relaxed) == 0
            && self.rows_held.load(Ordering::Relaxed) < self.row_limit.rows
    }

    // Makes the scan `queued`. While `may_enter_subdirectory` holds and the
    // subtree of its directory fits a part, it also reads everything below
    // the directory, depth first. Returns `true` if it stopped short of the
    // subtree's end, which ends the hand-over.
    fn read_subtree(
        &self,
        queued: QueuedScan,
        scratch: &mut ReaderScratch,
        handover: &mut Handover,
    ) -> bool {
        let QueuedScan {
            job,
            path,
            scan_of,
            slot,
        } = queued;
        let mut read = SubtreeRead {
            // The key of the directory, which a later scan's key ends on the
            // start of the scan.
            key: match scan_of {
                ScanOf::LaterWindow => slot.key[..slot.key.len() - 1].into(),
                ScanOf::Root | ScanOf::Directory { .. } => Arc::clone(&slot.key),
            },
            estimate: match scan_of {
                ScanOf::Directory { row } => Some(row),
                ScanOf::Root | ScanOf::LaterWindow => None,
            },
            slot,
            path,
            levels: Vec::new(),
            jobs: Vec::new(),
        };
        let mut next = Some((job, 0));
        loop {
            if let Some((job, place)) = next.take()
                && !self.scan_level(&mut read, job, place, scratch, handover)
            {
                break;
            }

            // Into the next subdirectory, up through those read to the end.
            let top = read.levels.last_mut().expect("a directory being read");
            let (items, text) = handover.rows(handover.scans[top.scan].0);
            if let Some(index) = (top.next..top.end)
                .find(|&index| matches!(items[index], ScanItem::Directory { .. }))
            {
                if !self.may_enter_subdirectory() {
                    break;
                }
                let ScanItem::Directory { name, place, .. } = items[index] else {
                    unreachable!("found as a directory above");
                };
                top.next = index + 1;
                let job = read.jobs[top.first_job + top.entered]
                    .take()
                    .expect("a job for every directory");
                top.entered += 1;
                read.path.truncate(top.path_len);
                read.path.push('/');
                read.path.push_str(text_of(text, name));
                next = Some((job, place));
                continue;
            }
            let mut level = read.levels.pop().expect("checked above");
            read.jobs.truncate(level.first_job);
            level.subtree.scans = level.scan..handover.scans.len();
            let Some(above) = read.levels.last_mut() else {
                handover.whole.push((read.slot, level.subtree));
                return false;
            };
            above.subtree.bytes += level.subtree.bytes;
            above.subtree.count += level.subtree.count;
            above.finished.push(level.subtree);
        }
        handover.stopped = Some(read);
        true
    }

    // Makes the scan of `job` and adds a level for it to `read`. The scan's
    // directory is the one `read` has just entered, at `place` in its
    // parent's listing. Returns `true` if the worker may read on below the
    // directory: the scan found nothing but rows, and the subtree still fits
    // a part.
    fn scan_level(
        &self,
        read: &mut SubtreeRead,
        job: ScanJob,
        place: usize,
        scratch: &mut ReaderScratch,
        handover: &mut Handover,
    ) -> bool {
        handover.make_room(&self.spares);
        let jobs = &mut read.jobs;
        let added = self.scanner.scan_into(
            job,
            &read.path,
            scratch,
            &mut || {
                let mut released = false;
                for job in jobs.iter_mut().flatten() {
                    released |= job.close_held_directory(&self.scanner.held);
                }
                released || self.release_queued_handles()
            },
            &mut handover.batch,
        );
        handover.entries += added.items.len();
        self.rows_held.fetch_add(added.count, Ordering::Relaxed);
        let first_job = jobs.len();
        jobs.extend(handover.batch.subdirectories.drain(..).map(Some));
        read.levels.push(ReadLevel {
            scan: handover.scans.len(),
            first_job,
            entered: 0,
            next: added.items.start,
            end: added.items.end,
            path_len: read.path.len(),
            place,
            later_windows: std::mem::take(&mut handover.batch.later_windows),
            subtree: SubtreeScans {
                scans: 0..0,
                bytes: added.bytes,
                count: added.count,
            },
            finished: Vec::new(),
        });
        // A scan with anything but rows is handed over as it is, since the
        // walk has to look at what it holds.
        let fits = added.plain
            && read.estimate.as_mut().is_some_and(|estimate| {
                *estimate += added.bytes;
                *estimate <= self.budget
            });
        handover.scans.push((handover.blocks.len(), added));
        fits
    }

    // Hands over what one worker read: fills the slots, and queues the scans
    // of the directories it did not enter.
    fn hand_over(&self, handover: Handover) {
        let Handover {
            batch,
            mut blocks,
            scans,
            whole,
            stopped,
            ..
        } = handover;
        let (rows, last) = batch.into_rows();
        blocks.push(rows);
        let read = ReadRows { blocks, scans };
        let mut filled: Vec<(Arc<UnitSlot>, WalkUnit)> = whole
            .into_iter()
            .map(|(slot, subtree)| (slot, read.whole_unit(subtree)))
            .collect();
        let mut queued: Vec<QueuedScan> = Vec::new();
        if let Some(stopped) = stopped {
            filled.push(read.stopped_unit(stopped, last, &mut queued));
        }

        let filled: Vec<Arc<UnitSlot>> = filled
            .into_iter()
            .map(|(slot, unit)| {
                slot.fill(unit);
                slot
            })
            .collect();
        let mut state = self.lock();
        state.reading -= 1;
        let added = queued.len();
        for scan in queued {
            state.queue.insert(Arc::clone(&scan.slot.key), scan);
        }
        let walk_sleeps_for_one = match &state.walk {
            WalkThread::Asleep { slot: Some(wanted) } => {
                filled.iter().any(|slot| Arc::ptr_eq(slot, wanted))
            }
            _ => false,
        };
        // This worker makes one of the new scans itself. Those waiting for a
        // descriptor may find one now.
        let workers_to_wake = added.saturating_sub(1).min(state.idle);
        let short_of_handles = state.short_of_handles > 0;
        drop(state);
        if walk_sleeps_for_one {
            self.wake_walk.notify_one();
        }
        if short_of_handles {
            self.wake_workers.notify_all();
        } else {
            for _ in 0..workers_to_wake {
                self.wake_workers.notify_one();
            }
        }
    }

    // Closes the directories that queued scans hold, for a scan that has no
    // handle left. With none to close, it waits for another worker to hand
    // over what it read, since a worker holds handles of its own until then.
    // Returns `false` if there was nothing to close and nobody to wait for.
    fn release_queued_handles(&self) -> bool {
        let mut state = self.lock();
        let mut released = false;
        for queued in state.queue.values_mut() {
            released |= queued.job.close_held_directory(&self.scanner.held);
        }
        if released {
            return true;
        }
        if state.reading <= 1 || state.closed {
            return false;
        }
        // Not counted while it waits, so that two waiting workers do not wait
        // for each other.
        state.reading -= 1;
        state.short_of_handles += 1;
        state = self.sleep_until_woken(state);
        state.short_of_handles -= 1;
        state.reading += 1;
        true
    }
}

// What one worker has read since it last handed over. Every scan shares one
// set of rows, so a directory costs no allocation of its own.
struct Handover {
    // The rows being filled, and those filled before them.
    batch: ScanBatch,
    blocks: Vec<Arc<ScanRows>>,
    // Every scan with the block its rows are in, in the order read, which
    // within a subtree is walk order.
    scans: Vec<(usize, AddedScan)>,
    entries: usize,
    // The subtrees read to their end, each for its slot.
    whole: Vec<(Arc<UnitSlot>, SubtreeScans)>,
    // Where the worker stopped short, if it did.
    stopped: Option<SubtreeRead>,
}

impl Handover {
    fn new(spares: &Arc<SpareRowBuffers>) -> Self {
        Self {
            batch: ScanBatch::in_spare_buffers(spares),
            blocks: Vec::new(),
            scans: Vec::new(),
            entries: 0,
            whole: Vec::new(),
            stopped: None,
        }
    }

    // Starts new rows if a scan might not fit in those being filled. Only
    // plain scans came before, so the full rows hold no failure.
    fn make_room(&mut self, spares: &Arc<SpareRowBuffers>) {
        if !self.batch.has_room_for_a_scan() {
            let full = std::mem::replace(&mut self.batch, ScanBatch::in_spare_buffers(spares));
            self.blocks.push(full.into_rows().0);
        }
    }

    // The items and the text of the rows in `block`.
    fn rows(&self, block: usize) -> (&[ScanItem], &str) {
        match self.blocks.get(block) {
            Some(rows) => (&rows.items, &rows.text),
            None => (self.batch.items(), self.batch.text()),
        }
    }
}

// The rows one worker handed over, which the units made of them share, and
// every scan with the block its rows are in.
struct ReadRows {
    blocks: Vec<Arc<ScanRows>>,
    scans: Vec<(usize, AddedScan)>,
}

impl ReadRows {
    fn directory_scan(&self, scan: usize) -> DirectoryScan {
        let (block, added) = &self.scans[scan];
        DirectoryScan {
            rows: Arc::clone(&self.blocks[*block]),
            items: added.items.clone(),
            errors: Vec::new(),
            unreadable: None,
            next: None,
        }
    }

    fn whole_unit(&self, subtree: SubtreeScans) -> WalkUnit {
        WalkUnit::Subtree {
            scans: subtree
                .scans
                .map(|scan| self.directory_scan(scan))
                .collect(),
            bytes: subtree.bytes,
            count: subtree.count,
        }
    }

    // The unit of the directory a worker stopped inside of, for its slot. It
    // holds the unit of each directory below it that the worker was inside
    // of. The scans of the subdirectories not entered go to `queued`. `last`
    // is how the worker's last scan ended.
    fn stopped_unit(
        &self,
        stopped: SubtreeRead,
        last: LastScan,
        queued: &mut Vec<QueuedScan>,
    ) -> (Arc<UnitSlot>, WalkUnit) {
        let SubtreeRead {
            slot,
            key,
            path,
            levels,
            mut jobs,
            ..
        } = stopped;
        let mut keys = vec![key];
        for level in &levels[1..] {
            let above = keys.last().expect("the first key");
            keys.push(subdirectory_key(above, level.place));
        }
        // From the innermost directory out. The last scan was of the
        // innermost, and only the last scan can have failed.
        let mut last = Some(last);
        let mut inner: Option<WalkUnit> = None;
        for (level, key) in levels.into_iter().zip(keys).rev() {
            let mut own = self.directory_scan(level.scan);
            if let Some(last) = last.take() {
                (own.errors, own.unreadable, own.next) = (last.errors, last.unreadable, last.next);
            }
            let directory = &path[..level.path_len];
            let rows = Arc::clone(&own.rows);
            let mut finished = level.finished.into_iter();
            let mut subdirectories = Vec::new();
            let found = own
                .items
                .clone()
                .filter_map(|index| match rows.items[index] {
                    ScanItem::Directory { name, place, .. } => Some((name, place)),
                    _ => None,
                });
            for (nth, (name, place)) in found.enumerate() {
                if let Some(subtree) = finished.next() {
                    subdirectories.push(UnitSource::Ready(Box::new(self.whole_unit(subtree))));
                } else if nth < level.entered {
                    let unit = inner.take().expect("the directory being read");
                    subdirectories.push(UnitSource::Ready(Box::new(unit)));
                } else {
                    let name = rows.text(name);
                    let scan = QueuedScan {
                        job: jobs[level.first_job + nth]
                            .take()
                            .expect("a job that was not entered"),
                        path: child_path(directory, name),
                        scan_of: ScanOf::Directory {
                            row: estimate(EntryKind::Directory, name, ""),
                        },
                        slot: UnitSlot::new(subdirectory_key(&key, place)),
                    };
                    subdirectories.push(UnitSource::Slot(Arc::clone(&scan.slot)));
                    queued.push(scan);
                }
            }
            let later_windows = level
                .later_windows
                .into_iter()
                .map(|job| {
                    let scan = QueuedScan {
                        slot: UnitSlot::new(later_scan_key(&key, job.window_start())),
                        job,
                        path: directory.to_owned(),
                        scan_of: ScanOf::LaterWindow,
                    };
                    let source = UnitSource::Slot(Arc::clone(&scan.slot));
                    queued.push(scan);
                    source
                })
                .collect();
            inner = Some(WalkUnit::Scan {
                scan: own,
                subdirectories,
                later_windows,
            });
        }
        (slot, inner.expect("a directory was read"))
    }
}

// The scans of a subtree, as a range of `Handover::scans`, and the estimate
// and number of its rows below its own row.
struct SubtreeScans {
    scans: Range<usize>,
    bytes: u64,
    count: usize,
}

// A worker's read of the subtree below one queued scan, while it goes on and
// where it stopped short of the subtree's end.
struct SubtreeRead {
    slot: Arc<UnitSlot>,
    // The key of the outermost directory.
    key: WalkKey,
    // The path of the innermost directory, which those of the others begin.
    path: String,
    // The directories the worker is inside of, the outermost first.
    levels: Vec<ReadLevel>,
    // The jobs of the subdirectories of every level, those of the innermost
    // last.
    jobs: Vec<Option<ScanJob>>,
    // The estimate of the outermost directory's row and of the rows read
    // below it. `None` for a subtree that is never taken in whole: the
    // root's, and what a later listing window of a directory holds.
    estimate: Option<u64>,
}

// A directory that `WorkerPool::read_subtree` is inside of.
struct ReadLevel {
    // Its scan in `Handover::scans`, and where the jobs of its subdirectories
    // start in the jobs of every level.
    scan: usize,
    first_job: usize,
    // How many of its subdirectories were entered, the next item to look at,
    // and the end of its items.
    entered: usize,
    next: usize,
    end: usize,
    // The length of its path, and its place in its parent's listing.
    path_len: usize,
    place: usize,
    // The scans of the rest of a directory that one scan did not read.
    later_windows: Vec<ScanJob>,
    // Its rows and those below it read so far, and each subdirectory read to
    // its end, in order.
    subtree: SubtreeScans,
    finished: Vec<SubtreeScans>,
}

// Tells the walk that a worker panicked, so that it does not wait for what
// will not come.
struct BreakOnPanic<'p, 'a>(&'p WorkerPool<'a>);

impl Drop for BreakOnPanic<'_, '_> {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        let mut state = self.0.lock();
        state.broken = true;
        state.closed = true;
        drop(state);
        self.0.wake_walk.notify_all();
        self.0.wake_workers.notify_all();
        self.0.wake_adder.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::{Awaited, RowLimit};

    const LIMIT: RowLimit = RowLimit {
        rows: 100,
        measuring_allowance: 10,
    };

    // The walk waits for the directory with key `[1, 3]`, and measures the
    // directory with key `[1]`.
    fn awaited() -> Awaited {
        Awaited {
            key: [1, 3].into(),
            measuring: 1,
        }
    }

    #[test]
    fn below_the_limit_any_scan_is_admitted() {
        assert!(LIMIT.admits(&[7], 99, None));
        assert!(LIMIT.admits(&[7], 99, Some(&awaited())));
    }

    #[test]
    fn at_the_limit_the_scan_the_walk_waits_for_is_admitted() {
        assert!(LIMIT.admits(&[1, 3], 100, Some(&awaited())));
        assert!(LIMIT.admits(&[1, 3], 100_000, Some(&awaited())));
    }

    #[test]
    fn at_the_limit_a_scan_outside_the_measured_directory_is_refused() {
        assert!(!LIMIT.admits(&[7], 100, None));
        assert!(!LIMIT.admits(&[7], 100, Some(&awaited())));
    }

    #[test]
    fn a_scan_below_the_measured_directory_is_admitted_up_to_the_allowance() {
        assert!(LIMIT.admits(&[1, 5], 109, Some(&awaited())));
        assert!(!LIMIT.admits(&[1, 5], 110, Some(&awaited())));
    }

    // The walk has the unit of `[1, 3]` and has not yet asked for anything
    // below it, because its sink keeps a part.
    #[test]
    fn a_scan_below_the_awaited_directory_is_refused_past_the_allowance() {
        assert!(LIMIT.admits(&[1, 3, 9], 109, Some(&awaited())));
        assert!(!LIMIT.admits(&[1, 3, 9], 110, Some(&awaited())));
    }
}
