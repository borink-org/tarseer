// Cutting: the walk in walk order, which decides where parts end. It runs on
// the calling thread. Without threads it reads each directory itself when it
// comes to it. With threads it takes what the workers of a `WorkerPool` have
// read ahead, and the workers build the parts it cuts.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use error_stack::{Report, ResultExt as _};

use super::assemble::{CutList, RowRange, RowSource, WholeSubtree};
use super::pool::{BuiltPart, UnitSlot, Waited, WorkerPool};
use super::reader::ReaderScratch;
use super::scan::{DirectoryScan, ScanItem, ScanJob, Scanner, child_path};
use super::{Cancelled, OnError, WalkError, WalkOptions, estimate};
use crate::manifest::{EntryKind, TreePart};

pub(super) type PartSink<'s> = dyn FnMut(TreePart) -> Result<(), Report<WalkError>> + 's;

/// What the walk takes in for a directory, or for a later listing window of a
/// large one.
pub(super) enum WalkUnit {
    /// One scan of a directory.
    Scan {
        scan: DirectoryScan,
        /// Where the unit of each subdirectory among the scan's items comes
        /// from, in walk order.
        subdirectories: Vec<UnitSource>,
        /// Where the units of the directory's later listing windows come
        /// from, in walk order. Only the scan of a first window has any.
        later_windows: Vec<UnitSource>,
    },
    /// A directory whose subtree was read to its end and fits a part, with
    /// the directory's own row.
    Subtree {
        /// The scans of the subtree's directories in walk order, the
        /// directory's own first.
        scans: Vec<DirectoryScan>,
        /// The estimate and the number of the rows below the directory.
        bytes: u64,
        count: usize,
    },
}

/// Where a unit comes from.
pub(super) enum UnitSource {
    /// Nothing has read it. The walk makes the scan when it comes to it.
    Unread(ScanJob),
    /// A worker reads it, or has read it.
    Slot(Arc<UnitSlot>),
    /// A worker read it with its parent.
    Ready(Box<WalkUnit>),
}

// A directory the walk is inside of. Row positions are absolute: the first
// row of the walk is at 0.
struct Level {
    // The scan of the listing window the walk is in.
    scan: DirectoryScan,
    // The next item of `scan`.
    next: usize,
    // Where the units of the subdirectories among the items not yet visited
    // come from, and those of the later listing windows of this directory.
    subdirectories: std::vec::IntoIter<UnitSource>,
    later_windows: std::vec::IntoIter<UnitSource>,
    // The length of this directory's relative path in `Walker::path`.
    path_len: usize,
    // The position of the directory's own row. The root has no row, and its
    // level holds 0.
    row: usize,
    // `Walker::total` before the directory's own row. The estimate of its
    // subtree so far is the difference.
    start_total: u64,
    // Whether the subtree has passed the budget, so that its children are cut
    // into sibling runs.
    split: bool,
    // For a split level, where the open sibling run starts, and the run's
    // estimate. The run is empty when it starts at the position of the next
    // row. `None` while the walk is inside a child that passed the budget.
    run_first: Option<usize>,
    run_bytes: u64,
    // For a measuring level, where its finished children start in
    // `Walker::completed`.
    completed: usize,
}

pub(super) struct Walker<'w> {
    options: &'w WalkOptions<'w>,
    scanner: &'w Scanner<'w>,
    pool: Option<&'w WorkerPool<'w>>,
    sink: &'w mut PartSink<'w>,
    // The rows that are not in a part yet, in walk order. The walk keeps where
    // they are and never copies them.
    waiting: VecDeque<RowSource>,
    // The position of the first waiting row, and of the next row to come.
    base: usize,
    position: usize,
    // The estimates of every row so far, added up.
    total: u64,
    // The relative path of the innermost level.
    path: String,
    stack: Vec<Level>,
    // The levels from this index on measure their subtrees against the
    // budget. Those before it are split.
    measuring: usize,
    // The position and the estimate of each finished child of the measuring
    // levels, those of the outer levels first.
    completed: Vec<(usize, u64)>,
    scratch: ReaderScratch,
    // How many parts were cut, and how many were given to the sink.
    cuts: usize,
    delivered: usize,
}

impl<'w> Walker<'w> {
    pub fn new(
        options: &'w WalkOptions<'w>,
        scanner: &'w Scanner<'w>,
        pool: Option<&'w WorkerPool<'w>>,
        sink: &'w mut PartSink<'w>,
    ) -> Self {
        Self {
            options,
            scanner,
            pool,
            sink,
            waiting: VecDeque::new(),
            base: 0,
            position: 0,
            total: 0,
            path: String::new(),
            stack: Vec::new(),
            measuring: 1,
            completed: Vec::new(),
            scratch: ReaderScratch::default(),
            cuts: 0,
            delivered: 0,
        }
    }

    /// Walks the tree below `root` and gives every part to the sink.
    pub fn run(&mut self, root: &Path) -> Result<(), Report<WalkError>> {
        let first = match self.pool {
            Some(pool) => UnitSource::Slot(pool.queue_root()),
            None => UnitSource::Unread(ScanJob::root()),
        };
        let WalkUnit::Scan {
            mut scan,
            subdirectories,
            later_windows,
        } = self.take_unit(first)?
        else {
            unreachable!("the root is never read as one unit");
        };
        // An error under either policy. Counting the root as a skip would
        // report an empty walk as a success.
        if let Some(error) = scan.unreadable.take() {
            return Err(error)
                .attach_with(|| format!("listing {}", root.display()))
                .change_context(WalkError);
        }
        self.stack.push(Level {
            next: scan.items.start,
            scan,
            subdirectories: subdirectories.into_iter(),
            later_windows: later_windows.into_iter(),
            path_len: 0,
            row: 0,
            start_total: 0,
            split: true,
            run_first: Some(0),
            run_bytes: 0,
            completed: 0,
        });

        while let Some(top) = self.stack.last_mut() {
            let index = top.next;
            if index == top.scan.items.end {
                if top.later_windows.len() > 0 {
                    self.read_next_window()?;
                } else {
                    self.finish_level()?;
                }
                continue;
            }
            top.next += 1;
            if self
                .options
                .cancel
                .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
            {
                return Err(Report::new(Cancelled).change_context(WalkError));
            }
            self.visit(index)?;
        }
        // Every part that is cut goes to the sink before the walk ends.
        while self.delivered < self.cuts {
            self.wait(None)?;
        }
        Ok(())
    }

    // Handles item `index` of the innermost level.
    fn visit(&mut self, index: usize) -> Result<(), Report<WalkError>> {
        let level = self.stack.len() - 1;
        let top = &mut self.stack[level];
        match top.scan.rows.items[index] {
            ScanItem::File { name, .. } => {
                let bytes = estimate(EntryKind::File, "", "") + name.len() as u64;
                self.visit_leaf(level, index, bytes)
            }
            ScanItem::Symlink { name, target, .. } => {
                let bytes =
                    estimate(EntryKind::Symlink, "", "") + (name.len() + target.len()) as u64;
                self.visit_leaf(level, index, bytes)
            }
            ScanItem::Directory { .. } => self.enter_directory(level, index),
            // The scan counted it.
            ScanItem::Skipped { .. } => Ok(()),
            ScanItem::Failed { .. } if self.options.on_error == OnError::Skip => Ok(()),
            ScanItem::Failed { name, what, error } => {
                let error = top.scan.errors[error as usize]
                    .take()
                    .expect("each error is reported once");
                self.path.truncate(top.path_len);
                let path = match name {
                    Some(name) => child_path(&self.path, top.scan.rows.text(name)),
                    None => self.path.clone(),
                };
                Err(error)
                    .attach_with(|| format!("{what} of {path}"))
                    .change_context(WalkError)
            }
        }
    }

    // Takes in the row of a file or a symlink: item `index` of `level`, with
    // an estimate of `bytes`.
    fn visit_leaf(
        &mut self,
        level: usize,
        index: usize,
        bytes: u64,
    ) -> Result<(), Report<WalkError>> {
        self.add_waiting_row(level, index);
        let position = self.position;
        self.position += 1;
        self.total += bytes;
        self.finish_child(level, position, bytes)?;
        self.check_budget()
    }

    // Enters the directory at item `index` of `level`.
    fn enter_directory(&mut self, level: usize, index: usize) -> Result<(), Report<WalkError>> {
        let top = &mut self.stack[level];
        let source = top
            .subdirectories
            .next()
            .expect("a unit for every directory a scan found");
        let ScanItem::Directory { name, .. } = top.scan.rows.items[index] else {
            unreachable!("the caller found a directory");
        };
        let name_len = name.len();
        let parent_len = top.path_len;
        self.path.truncate(parent_len);
        if parent_len > 0 {
            self.path.push('/');
        }
        self.path.push_str(top.scan.rows.text(name));
        let bytes = estimate(EntryKind::Directory, "", "") + name_len as u64;
        self.add_waiting_row(level, index);
        let row = self.position;
        self.position += 1;

        match self.take_unit(source)? {
            // Nothing below it can be cut, so it goes into its parent as one
            // child.
            WalkUnit::Subtree {
                scans,
                bytes: below,
                count,
            } => {
                self.position += count;
                self.total += bytes + below;
                if count > 0 {
                    self.waiting.push_back(RowSource::Subtree(WholeSubtree {
                        scans,
                        depth: level + 1,
                        count,
                    }));
                }
                self.finish_child(level, row, bytes + below)?;
                self.check_budget()
            }
            WalkUnit::Scan {
                mut scan,
                subdirectories,
                later_windows,
            } => {
                // Under `Skip` the scan counted it, and it holds nothing.
                if let Some(error) = scan.unreadable.take()
                    && self.options.on_error == OnError::Fail
                {
                    return Err(error)
                        .attach_with(|| format!("listing {}", self.path))
                        .change_context(WalkError);
                }
                self.stack.push(Level {
                    next: scan.items.start,
                    scan,
                    subdirectories: subdirectories.into_iter(),
                    later_windows: later_windows.into_iter(),
                    path_len: self.path.len(),
                    row,
                    start_total: self.total,
                    split: false,
                    run_first: None,
                    run_bytes: 0,
                    completed: self.completed.len(),
                });
                self.total += bytes;
                self.check_budget()
            }
        }
    }

    // Returns the unit of `source`, from wherever it comes. The path of the
    // unit's directory is `self.path`.
    fn take_unit(&mut self, source: UnitSource) -> Result<WalkUnit, Report<WalkError>> {
        match source {
            UnitSource::Ready(unit) => Ok(*unit),
            UnitSource::Slot(slot) => loop {
                if let Some(unit) = self.wait(Some(&slot))? {
                    return Ok(unit);
                }
            },
            UnitSource::Unread(job) => {
                let scanner = self.scanner;
                let stack = &mut self.stack;
                // With no handle left, the scan closes the directories that
                // the jobs of the levels hold.
                let output = scanner.scan(job, &self.path, &mut self.scratch, &mut || {
                    let mut released = false;
                    for level in stack.iter_mut() {
                        let sources = level
                            .subdirectories
                            .as_mut_slice()
                            .iter_mut()
                            .chain(level.later_windows.as_mut_slice());
                        for source in sources {
                            if let UnitSource::Unread(job) = source {
                                released |= job.close_held_directory(&scanner.held);
                            }
                        }
                    }
                    released
                });
                let unread =
                    |jobs: Vec<ScanJob>| jobs.into_iter().map(UnitSource::Unread).collect();
                Ok(WalkUnit::Scan {
                    scan: output.scan,
                    subdirectories: unread(output.subdirectories),
                    later_windows: unread(output.later_windows),
                })
            }
        }
    }

    // Waits a while for `slot` to be filled, or with no slot for the next
    // part. Returns the unit if it came. A part that came first goes to the
    // sink, and the caller waits again.
    fn wait(
        &mut self,
        slot: Option<&Arc<UnitSlot>>,
    ) -> Result<Option<WalkUnit>, Report<WalkError>> {
        let pool = self.pool.expect("only a walk with threads waits");
        match pool.wait_for(slot, self.measuring) {
            Waited::Unit(unit) => Ok(Some(unit)),
            Waited::Part(built) => {
                self.deliver(pool, built)?;
                Ok(None)
            }
            // Raising the flag wakes nobody, so a wait looks at it now and then.
            Waited::Nothing => match self.options.cancel {
                Some(cancel) if cancel.load(Ordering::Relaxed) => {
                    Err(Report::new(Cancelled).change_context(WalkError))
                }
                _ => Ok(None),
            },
        }
    }

    // Gives the sink a part that a worker built.
    fn deliver(
        &mut self,
        pool: &WorkerPool<'_>,
        built: BuiltPart,
    ) -> Result<(), Report<WalkError>> {
        let part = built?;
        let rows = part.len();
        self.delivered += 1;
        (self.sink)(part)?;
        pool.rows_delivered(rows);
        Ok(())
    }

    // Replaces the scan of the innermost level, which the walk has used up,
    // with the scan of the directory's next listing window.
    fn read_next_window(&mut self) -> Result<(), Report<WalkError>> {
        let level = self.stack.len() - 1;
        self.path.truncate(self.stack[level].path_len);
        let source = self.stack[level]
            .later_windows
            .next()
            .expect("a unit for each later window of a directory that has more");
        let WalkUnit::Scan {
            scan,
            subdirectories,
            ..
        } = self.take_unit(source)?
        else {
            unreachable!("a later window of a directory is never a whole subtree");
        };
        let top = &mut self.stack[level];
        top.next = scan.items.start;
        top.scan = scan;
        top.subdirectories = subdirectories.into_iter();
        Ok(())
    }

    // Adds item `index` of the level at `depth` to the waiting rows.
    fn add_waiting_row(&mut self, depth: usize, index: usize) {
        let rows = &self.stack[depth].scan.rows;
        // The last row range grows if it ends right before this item of the
        // same directory. Scans of several directories can share their rows.
        if let Some(RowSource::Range(last)) = self.waiting.back_mut()
            && last.to == index
            && last.depth == depth
            && Arc::ptr_eq(&last.rows, rows)
        {
            last.to = index + 1;
            last.count += 1;
            return;
        }
        self.waiting.push_back(RowSource::Range(RowRange {
            rows: Arc::clone(rows),
            from: index,
            to: index + 1,
            depth,
            count: 1,
        }));
    }

    // Records that a child of `level` is finished. Its row is at `position`,
    // and the row and everything below it have an estimate of `bytes`.
    fn finish_child(
        &mut self,
        level: usize,
        position: usize,
        bytes: u64,
    ) -> Result<(), Report<WalkError>> {
        if self.stack[level].split {
            self.add_to_run(level, position, bytes)
        } else {
            self.completed.push((position, bytes));
            Ok(())
        }
    }

    // Adds a finished child of the split `level` to its open sibling run. A
    // child that does not fit the run closes it and starts the next.
    fn add_to_run(
        &mut self,
        level: usize,
        position: usize,
        bytes: u64,
    ) -> Result<(), Report<WalkError>> {
        let open = &self.stack[level];
        if open.run_first.is_some_and(|first| first < position)
            && open.run_bytes + bytes > self.options.budget
        {
            self.seal(position)?;
            let open = &mut self.stack[level];
            open.run_first = Some(position);
            open.run_bytes = 0;
        }
        self.stack[level].run_bytes += bytes;
        Ok(())
    }

    // Splits every measuring level whose subtree has passed the budget, the
    // outermost first. Only the outermost can be the first to pass it.
    fn check_budget(&mut self) -> Result<(), Report<WalkError>> {
        while self.measuring < self.stack.len()
            && self.total - self.stack[self.measuring].start_total > self.options.budget
        {
            self.split(self.measuring)?;
            self.measuring += 1;
        }
        Ok(())
    }

    // Splits `level`, whose parent is split already.
    fn split(&mut self, level: usize) -> Result<(), Report<WalkError>> {
        let row = self.stack[level].row;
        // This child closes the open sibling run of its parent.
        if self.stack[level - 1]
            .run_first
            .is_some_and(|first| first < row)
        {
            self.seal(row)?;
        }
        let parent = &mut self.stack[level - 1];
        parent.run_first = None;
        parent.run_bytes = 0;

        let this = &mut self.stack[level];
        this.split = true;
        this.run_first = Some(row + 1);
        this.run_bytes = 0;
        // Its finished children go into sibling runs. In `completed`, those
        // of the levels below it follow them.
        let from = this.completed;
        let to = self
            .stack
            .get(level + 1)
            .map_or(self.completed.len(), |below| below.completed);
        let children: Vec<(usize, u64)> = self.completed.drain(from..to).collect();
        for below in &mut self.stack[level + 1..] {
            below.completed -= to - from;
        }
        for (position, bytes) in children {
            self.add_to_run(level, position, bytes)?;
        }
        Ok(())
    }

    // Leaves the innermost level, whose rows the walk has all taken in.
    fn finish_level(&mut self) -> Result<(), Report<WalkError>> {
        let level = self.stack.len() - 1;
        let end = self.position;
        if level == 0 {
            self.seal(end)?;
            self.stack.pop();
            return Ok(());
        }

        // The level is still on the stack when its last part is sealed. A
        // part that starts inside this directory needs it for its stem.
        let this = &self.stack[level];
        // The directory's own row is still waiting here only when that row
        // alone passes the budget. It is sealed now, so that it does not go
        // into the part of a later sibling.
        if this.split && (this.run_first.is_some_and(|first| first < end) || self.base <= this.row)
        {
            self.seal(end)?;
        }
        let done = self.stack.pop().expect("a level to finish");
        self.completed.truncate(done.completed);
        self.measuring = self.measuring.min(level);
        if done.split {
            let parent = &mut self.stack[level - 1];
            parent.run_first = Some(end);
            parent.run_bytes = 0;
        } else {
            self.finish_child(level - 1, done.row, self.total - done.start_total)?;
        }
        self.path.truncate(self.stack[level - 1].path_len);
        Ok(())
    }

    // Seals every waiting row before the position `end` into a part.
    fn seal(&mut self, end: usize) -> Result<(), Report<WalkError>> {
        let count = end - self.base;
        if count == 0 {
            return Ok(());
        }
        // The stem is the names of the levels above the first row.
        let first = self.waiting.front().expect("a row for every position");
        let stem = (1..=first.depth())
            .map(|level| {
                let start = match self.stack[level - 1].path_len {
                    0 => 0,
                    parent_len => parent_len + 1,
                };
                self.path[start..self.stack[level].path_len].to_owned()
            })
            .collect();

        let mut sources = Vec::new();
        let mut left = count;
        while left > 0 {
            let front = self.waiting.front_mut().expect("a row for every position");
            if front.count() <= left {
                left -= front.count();
                sources.extend(self.waiting.pop_front());
            } else {
                let RowSource::Range(range) = front else {
                    unreachable!("a part is never cut inside a subtree that fits one");
                };
                sources.push(RowSource::Range(range.split_off_front(left)));
                left = 0;
            }
        }
        self.base = end;
        let cut_list = CutList { stem, sources };
        let Some(pool) = self.pool else {
            return (self.sink)(cut_list.build_part().change_context(WalkError)?);
        };
        pool.queue_part(cut_list);
        self.cuts += 1;
        // The parts built by now go to the sink before more are cut.
        while let Some(built) = pool.take_built() {
            self.deliver(pool, built)?;
        }
        Ok(())
    }
}
