// Scanning: everything the walk reads about one directory, read at once. A
// scan lists the directory, asks the filter about each entry, and reads the
// metadata of those it keeps. It touches nothing but its own directory, so
// scans of different directories can run on different threads. It also counts
// what it skipped and tells the progress receiver what it found.

use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::reader::{self, Directory, DirectoryListing, ListedEntry, ListedKind, ReaderScratch};
use super::{
    Candidate, Filter, Listing, Metadata, OnError, Progress, SkipReason, Skips, WalkOptions,
    estimate,
};
use crate::manifest::{EntryKind, Timestamp};

/// The most open directories that waiting jobs may hold between them.
pub(super) const MAX_HELD_DIRECTORIES: usize = 128;

/// The most entries one scan reads, which is the size of a listing window. A
/// directory with more is read by several scans, one for each window, and
/// they can run on different threads. The walk never holds the metadata of
/// more than this many of a directory's entries at once.
pub(super) const WINDOW_ENTRIES: usize = 1024;

/// The most subdirectories in one listing window. A scan opens each directory
/// it finds, and that waits for storage when the directory's record is not
/// cached. A directory with more subdirectories is read by several scans, so
/// that several threads open them at once.
pub(super) const WINDOW_DIRECTORIES: usize = 64;

// Where the listing window of `listing` that starts at `start` ends: after
// `WINDOW_ENTRIES` entries or `WINDOW_DIRECTORIES` directories, whichever
// comes first.
fn window_end(listing: &DirectoryListing, start: usize) -> usize {
    let mut directories = 0;
    let limit = listing.entries.len().min(start + WINDOW_ENTRIES);
    for (place, entry) in listing.entries[start..limit].iter().enumerate() {
        if entry.kind == ListedKind::Directory {
            directories += 1;
            if directories == WINDOW_DIRECTORIES {
                return start + place + 1;
            }
        }
    }
    limit
}

/// A scan waiting to be made.
///
/// A job holds neither the path of its directory nor its place in the walk.
/// Whoever makes the scan knows both, and a walk would otherwise allocate
/// twice for every directory it finds.
pub(super) enum ScanJob {
    /// Open and list a directory, and read its first listing window.
    FirstWindow(OpenedAhead),
    /// Read the listing window that starts at `start` of a directory that an
    /// earlier scan listed.
    LaterWindow {
        listed: Arc<ListedDirectory>,
        start: usize,
    },
}

/// What the scan of a directory's parent did to open the directory ahead of
/// the directory's own scan.
pub(super) enum OpenedAhead {
    /// It opened the directory, and the job holds it.
    Open(Directory),
    /// It could not open the directory.
    Refused(io::Error),
    /// It did not open the directory, because too many were held, or the job
    /// closed it again. The scan opens it by the path it is given.
    NotOpened,
}

impl ScanJob {
    /// The job of the root.
    pub fn root() -> Self {
        Self::FirstWindow(OpenedAhead::NotOpened)
    }

    /// Where in its directory's listing this scan starts.
    pub fn window_start(&self) -> usize {
        match self {
            Self::FirstWindow { .. } => 0,
            Self::LaterWindow { start, .. } => *start,
        }
    }

    /// Closes the directory this job holds for its scan, if it holds one that
    /// the scan can open again. Returns `true` if it did.
    pub fn close_held_directory(&mut self, held: &HeldDirectories) -> bool {
        match self {
            Self::FirstWindow(ahead @ OpenedAhead::Open(_)) if Directory::HOLDS_A_HANDLE => {
                *ahead = OpenedAhead::NotOpened;
                held.let_go();
                true
            }
            _ => false,
        }
    }
}

/// A directory with more than [`WINDOW_ENTRIES`] entries, shared by its scans.
pub(super) struct ListedDirectory {
    path: String,
    directory: Directory,
    listing: DirectoryListing,
}

// A directory that is being read: its path relative to the root, which is
// empty for the root, and its listing.
struct Within<'a> {
    path: &'a str,
    directory: &'a Directory,
    listing: &'a DirectoryListing,
    // Where the listing's names are in the text of the rows, if the scan
    // copied them there all at once. A name's span is then known without a
    // copy of its own.
    names_at: Option<u32>,
}

impl ListedDirectory {
    fn within(&self) -> Within<'_> {
        Within {
            path: &self.path,
            directory: &self.directory,
            listing: &self.listing,
            // A scan of a part of a large directory copies only its names.
            names_at: None,
        }
    }
}

/// What [`Scanner::scan`] returns.
pub(super) struct ScanOutput {
    pub scan: DirectoryScan,
    /// One job for each directory among the scan's items, in walk order.
    pub subdirectories: Vec<ScanJob>,
    /// The jobs of the directory's later listing windows, in walk order.
    pub later_windows: Vec<ScanJob>,
}

/// The scans that one thread makes into the same rows, one after another,
/// while they are being made. [`Scanner::scan_into`] adds a scan.
#[derive(Default)]
pub(super) struct ScanBatch {
    reading: Reading,
    /// One job for each directory among the items of the scans added since
    /// the caller last emptied this, in walk order.
    pub subdirectories: Vec<ScanJob>,
    /// The jobs of the later listing windows of the directory last scanned,
    /// in walk order.
    pub later_windows: Vec<ScanJob>,
    // Where the buffers of the rows go when nothing needs them any more.
    spares: Option<Arc<SpareRowBuffers>>,
}

/// A range of [`ScanRows::text`].
#[derive(Debug, Clone, Copy)]
pub(super) struct TextSpan {
    start: u32,
    len: u32,
}

impl TextSpan {
    /// The length of the text, in bytes.
    pub const fn len(self) -> usize {
        self.len as usize
    }
}

/// One thing a scan found. A scan's items are in walk order.
#[derive(Clone, Copy)]
pub(super) enum ScanItem {
    File {
        name: TextSpan,
        size: u64,
        mtime: Option<Timestamp>,
        mode: u32,
    },
    Symlink {
        name: TextSpan,
        target: TextSpan,
        mtime: Option<Timestamp>,
        directory: Option<bool>,
    },
    /// The nth directory of a scan belongs to the nth job the scan returned.
    /// `place` is where the listing has it, which its job's key is made of.
    Directory {
        name: TextSpan,
        place: usize,
        mtime: Option<Timestamp>,
        mode: u32,
    },
    /// An entry the walk does not record. Its name is lossy if it was not
    /// UTF-8.
    Skipped { name: TextSpan, reason: SkipReason },
    /// An entry that could not be read: its name if that is known, what could
    /// not be read, and the error's place in [`DirectoryScan::errors`].
    Failed {
        name: Option<TextSpan>,
        what: &'static str,
        error: u32,
    },
}

impl ScanItem {
    /// Returns `true` if the walk records this item as a row.
    pub fn is_row(&self) -> bool {
        matches!(
            self,
            Self::File { .. } | Self::Symlink { .. } | Self::Directory { .. }
        )
    }
}

/// The items that one or more scans found, and the text of their names and
/// link targets. Parts are built from them. Several parts can share them, so
/// they do not change once the scans are done.
#[derive(Default)]
pub(super) struct ScanRows {
    pub text: String,
    pub items: Vec<ScanItem>,
    spares: Option<Arc<SpareRowBuffers>>,
}

impl Drop for ScanRows {
    fn drop(&mut self) {
        if let Some(spares) = &self.spares {
            spares.keep(
                std::mem::take(&mut self.text),
                std::mem::take(&mut self.items),
            );
        }
    }
}

/// The buffers of rows that nothing needs any more, for the next scans to
/// fill. At most [`SpareRowBuffers::KEPT`] are kept.
///
/// The buffers of a [`ScanBatch`] grow up to one block, and a batch that
/// fills a block goes on in the next. Kept buffers come back at the size they
/// grew to, so they rarely grow again. Growing copies what a buffer holds,
/// and an allocator may copy it into memory it has not touched yet. A block
/// allocated whole would cost a batch of a few rows as much as a large one.
#[derive(Default)]
pub(super) struct SpareRowBuffers(Mutex<Vec<(String, Vec<ScanItem>)>>);

impl SpareRowBuffers {
    const KEPT: usize = 16;
    // The items one block holds: four full listing windows.
    const BLOCK_ITEMS: usize = 4 * WINDOW_ENTRIES;
    // The bytes of text one block holds.
    const BLOCK_TEXT: usize = 256 << 10;
    // The bytes of text a block keeps free for the next scan. The names of
    // one listing window are rarely longer.
    const SCAN_TEXT: usize = 32 << 10;

    fn keep(&self, mut text: String, mut items: Vec<ScanItem>) {
        text.clear();
        items.clear();
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.len() < Self::KEPT {
            kept.push((text, items));
        }
    }
}

impl ScanRows {
    pub fn text(&self, span: TextSpan) -> &str {
        text_of(&self.text, span)
    }
}

/// The part of `text` that `span` names.
pub(super) fn text_of(text: &str, span: TextSpan) -> &str {
    &text[span.start as usize..(span.start + span.len) as usize]
}

/// What one scan found in its directory.
pub(super) struct DirectoryScan {
    pub rows: Arc<ScanRows>,
    /// Which of the rows' items are this scan's. The scans of a subtree that
    /// one thread read share their rows, so that a directory costs no
    /// allocation of its own. An item is named by its place in the rows.
    pub items: Range<usize>,
    pub errors: Vec<Option<io::Error>>,
    /// Set when the directory could not be opened or listed. It then holds no
    /// items.
    pub unreadable: Option<io::Error>,
    /// Where in the listing the next scan of this directory starts, if this
    /// scan did not reach the end.
    pub next: Option<usize>,
}

// The rows of a `ScanBatch` while its scans are being made, and how the
// last of them ended.
#[derive(Default)]
struct Reading {
    text: String,
    items: Vec<ScanItem>,
    bytes: u64,
    count: usize,
    errors: Vec<Option<io::Error>>,
    unreadable: Option<io::Error>,
    next: Option<usize>,
}

impl Reading {
    fn push_text(&mut self, text: &str) -> io::Result<TextSpan> {
        let start = self.text.len();
        self.text.push_str(text);
        self.span_since(start)
    }

    // The span of what was appended to the text since `start`. If the text
    // would pass 4 GiB, it is cut back to `start` and this is an error.
    fn span_since(&mut self, start: usize) -> io::Result<TextSpan> {
        let (Ok(from), Ok(to)) = (u32::try_from(start), u32::try_from(self.text.len())) else {
            self.text.truncate(start);
            return Err(io::Error::other(
                "the directory's names are larger than 4 GiB",
            ));
        };
        Ok(TextSpan {
            start: from,
            len: to - from,
        })
    }

    // Records a symlink. `read` appends its target to the text, and returns
    // `false` if the target is not UTF-8.
    fn push_symlink(
        &mut self,
        name: TextSpan,
        read: impl FnOnce(&mut String) -> io::Result<bool>,
        mtime: Option<Timestamp>,
        directory: Option<bool>,
    ) -> io::Result<()> {
        let start = self.text.len();
        match read(&mut self.text) {
            Ok(true) => {}
            Ok(false) => {
                self.text.truncate(start);
                self.items.push(ScanItem::Skipped {
                    name,
                    reason: SkipReason::NonUtf8,
                });
                return Ok(());
            }
            Err(error) => {
                self.text.truncate(start);
                self.push_failure(Some(name), "target", error);
                return Ok(());
            }
        }
        let target = self.span_since(start)?;
        let (name_len, target_len) = (name.len as usize, target.len as usize);
        self.bytes += estimate(EntryKind::Symlink, "", "") + (name_len + target_len) as u64;
        self.count += 1;
        self.items.push(ScanItem::Symlink {
            name,
            target,
            mtime,
            directory,
        });
        Ok(())
    }

    // Counts a row that is about to be pushed.
    fn count_row(&mut self, kind: EntryKind, name: &str, target: &str) {
        self.bytes += estimate(kind, name, target);
        self.count += 1;
    }

    fn push_failure(&mut self, name: Option<TextSpan>, what: &'static str, error: io::Error) {
        let slot = u32::try_from(self.errors.len()).expect("fewer errors than entries");
        self.errors.push(Some(error));
        self.items.push(ScanItem::Failed {
            name,
            what,
            error: slot,
        });
    }
}

// An entry the filter kept: its name, its kind as the walk records it and as
// the listing gave it, and its metadata if that had to be read already.
struct Offered<'l> {
    name: &'l str,
    kind: EntryKind,
    listed_kind: ListedKind,
    stat: Option<reader::Stat>,
}

/// What one scan added to a [`ScanBatch`] that takes several.
pub(super) struct AddedScan {
    /// The scan's items, by their places in the rows.
    pub items: Range<usize>,
    pub bytes: u64,
    pub count: usize,
    /// Whether the scan read its directory to the end and found nothing but
    /// rows.
    pub plain: bool,
}

/// How the last scan of a [`ScanBatch`] ended. The fields are those of
/// [`DirectoryScan`].
pub(super) struct LastScan {
    pub errors: Vec<Option<io::Error>>,
    pub unreadable: Option<io::Error>,
    pub next: Option<usize>,
}

impl ScanBatch {
    /// An empty batch. It fills buffers that `spares` kept, if `spares` has
    /// any, and its rows give their buffers back to `spares`.
    pub fn in_spare_buffers(spares: &Arc<SpareRowBuffers>) -> Self {
        let kept = spares
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        let (text, items) = kept.unwrap_or_default();
        Self {
            reading: Reading {
                text,
                items,
                ..Reading::default()
            },
            spares: Some(Arc::clone(spares)),
            ..Self::default()
        }
    }

    /// The items found so far.
    pub fn items(&self) -> &[ScanItem] {
        &self.reading.items
    }

    /// The text that the spans of the items found so far name.
    pub fn text(&self) -> &str {
        &self.reading.text
    }

    /// Whether another scan fits in the block that this batch fills.
    pub fn has_room_for_a_scan(&self) -> bool {
        let Reading { text, items, .. } = &self.reading;
        items.is_empty()
            || (items.len() + WINDOW_ENTRIES <= SpareRowBuffers::BLOCK_ITEMS
                && text.len() + SpareRowBuffers::SCAN_TEXT <= SpareRowBuffers::BLOCK_TEXT)
    }

    /// Ends the batch. Returns the rows of its scans, and how the last scan
    /// ended. Only the last can have failed, because the caller adds no scan
    /// after one that is not plain.
    pub fn into_rows(self) -> (Arc<ScanRows>, LastScan) {
        let Reading {
            text,
            items,
            errors,
            unreadable,
            next,
            ..
        } = self.reading;
        let rows = ScanRows {
            text,
            items,
            spares: self.spares,
        };
        let last = LastScan {
            errors,
            unreadable,
            next,
        };
        (Arc::new(rows), last)
    }

    // Ends a batch of one scan.
    fn into_output(self) -> ScanOutput {
        let Reading {
            text,
            items,
            errors,
            unreadable,
            next,
            ..
        } = self.reading;
        ScanOutput {
            scan: DirectoryScan {
                items: 0..items.len(),
                rows: Arc::new(ScanRows {
                    text,
                    items,
                    spares: self.spares,
                }),
                errors,
                unreadable,
                next,
            },
            subdirectories: self.subdirectories,
            later_windows: self.later_windows,
        }
    }
}

/// How many open directories the waiting jobs hold, and how many they may.
pub(super) struct HeldDirectories {
    count: AtomicUsize,
    limit: AtomicUsize,
}

impl HeldDirectories {
    pub fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            limit: AtomicUsize::new(MAX_HELD_DIRECTORIES),
        }
    }

    fn try_hold(&self) -> bool {
        self.count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < self.limit.load(Ordering::Relaxed)).then_some(count + 1)
            })
            .is_ok()
    }

    /// Records that a job gave its directory up, to a scan or to a release.
    pub fn let_go(&self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }

    // The process has fewer handles to spare than the limit assumed.
    fn ran_out(&self) {
        let count = self.count.load(Ordering::Relaxed);
        self.limit.fetch_min(count, Ordering::Relaxed);
    }
}

/// What one thread uses for every scan it makes.
#[derive(Default)]
pub(super) struct ScanScratch {
    reader: ReaderScratch,
    // The root and the path of a directory that is opened by its path.
    opened_path: PathBuf,
}

/// What every scan of one walk shares.
pub(super) struct Scanner<'a> {
    pub root: &'a Path,
    pub filter: Option<&'a dyn Filter>,
    pub progress: Option<&'a dyn Progress>,
    pub on_error: OnError,
    pub metadata: Metadata,
    pub held: HeldDirectories,
    skips: SkipCounts,
}

// What the scans skipped so far, counted by `SkipReason`.
#[derive(Default)]
struct SkipCounts {
    special: AtomicU32,
    non_utf8: AtomicU32,
    unreadable: AtomicU32,
    failed: AtomicU32,
}

impl SkipCounts {
    fn of(&self, reason: SkipReason) -> &AtomicU32 {
        match reason {
            SkipReason::Special => &self.special,
            SkipReason::NonUtf8 => &self.non_utf8,
            SkipReason::Unreadable => &self.unreadable,
            SkipReason::Failed => &self.failed,
        }
    }
}

impl<'a> Scanner<'a> {
    pub fn new(root: &'a Path, options: &WalkOptions<'a>) -> Self {
        Self {
            root,
            filter: options.filter,
            progress: options.progress,
            on_error: options.on_error,
            metadata: options.metadata,
            held: HeldDirectories::new(),
            skips: SkipCounts::default(),
        }
    }

    /// What the scans skipped so far.
    pub fn skips(&self) -> Skips {
        let count = |reason| self.skips.of(reason).load(Ordering::Relaxed);
        Skips {
            special: count(SkipReason::Special),
            non_utf8: count(SkipReason::NonUtf8),
            unreadable: count(SkipReason::Unreadable),
            failed: count(SkipReason::Failed),
        }
    }

    /// Makes the scan of `job`, whose directory is at `path`, relative to the
    /// root.
    ///
    /// `release` is called when the process has no handle left to open the
    /// directory with. It closes directories that waiting jobs hold and
    /// returns `true`, or returns `false` if there was nothing to close.
    pub fn scan(
        &self,
        job: ScanJob,
        path: &str,
        scratch: &mut ScanScratch,
        release: &mut dyn FnMut() -> bool,
    ) -> ScanOutput {
        let mut batch = ScanBatch::default();
        self.scan_into(job, path, scratch, release, &mut batch);
        batch.into_output()
    }

    /// Makes the scan of `job` and adds what it finds to `batch`, which may
    /// hold other scans already. The jobs of the subdirectories are added to
    /// [`ScanBatch::subdirectories`], and those of the directory's later
    /// listing windows to [`ScanBatch::later_windows`].
    pub fn scan_into(
        &self,
        job: ScanJob,
        path: &str,
        scratch: &mut ScanScratch,
        release: &mut dyn FnMut() -> bool,
        batch: &mut ScanBatch,
    ) -> AddedScan {
        let (items, bytes, count) = (
            batch.reading.items.len(),
            batch.reading.bytes,
            batch.reading.count,
        );
        let unreadable = batch.reading.unreadable.is_some();
        if job.window_start() == 0
            && let Some(progress) = self.progress
        {
            progress.entered(path);
        }
        self.read_window(job, path, scratch, release, batch);
        let reading = &batch.reading;
        let added = items..reading.items.len();
        let only_rows = reading.count - count == added.len();
        if !only_rows || self.progress.is_some() || (!unreadable && reading.unreadable.is_some()) {
            self.report(path, reading, added.clone(), !unreadable);
        }
        AddedScan {
            plain: only_rows
                && batch.later_windows.is_empty()
                && reading.unreadable.is_none()
                && reading.next.is_none(),
            items: added,
            bytes: reading.bytes - bytes,
            count: reading.count - count,
        }
    }

    // Counts what a scan skipped, and tells the progress receiver what it
    // found. `fresh` is `false` if `unreadable` was set before the scan.
    fn report(&self, path: &str, reading: &Reading, items: Range<usize>, fresh: bool) {
        // The root is never skipped: an empty walk would look like a success.
        if fresh
            && reading.unreadable.is_some()
            && self.on_error == OnError::Skip
            && !path.is_empty()
        {
            self.skip(path, SkipReason::Unreadable);
        }
        for item in &reading.items[items] {
            match *item {
                ScanItem::Skipped { name, reason } => {
                    self.skip(&child_path(path, text_of(&reading.text, name)), reason);
                }
                ScanItem::Failed { name, .. } if self.on_error == OnError::Skip => match name {
                    Some(name) => self.skip(
                        &child_path(path, text_of(&reading.text, name)),
                        SkipReason::Failed,
                    ),
                    None => self.skip(path, SkipReason::Failed),
                },
                ScanItem::Failed { .. } => {}
                ScanItem::File { size, .. } => self.recorded(EntryKind::File, size),
                ScanItem::Symlink { .. } => self.recorded(EntryKind::Symlink, 0),
                ScanItem::Directory { .. } => self.recorded(EntryKind::Directory, 0),
            }
        }
    }

    fn skip(&self, path: &str, reason: SkipReason) {
        self.skips.of(reason).fetch_add(1, Ordering::Relaxed);
        if let Some(progress) = self.progress {
            progress.skipped(path, reason);
        }
    }

    fn recorded(&self, kind: EntryKind, size: u64) {
        if let Some(progress) = self.progress {
            progress.recorded(kind, size);
        }
    }

    // Reads the listing window of `job` into `batch`. For a first window it
    // opens and lists the directory first.
    fn read_window(
        &self,
        job: ScanJob,
        path: &str,
        scratch: &mut ScanScratch,
        release: &mut dyn FnMut() -> bool,
        batch: &mut ScanBatch,
    ) {
        let ahead = match job {
            ScanJob::LaterWindow { listed, start } => {
                let entries = listed.listing.entries.len() - start;
                batch.reading.items.reserve(entries.min(WINDOW_ENTRIES));
                self.read_entries(&listed.within(), start, batch);
                return;
            }
            ScanJob::FirstWindow(ahead) => ahead,
        };
        let directory = match ahead {
            OpenedAhead::Refused(error) => {
                batch.reading.unreadable = Some(error);
                return;
            }
            OpenedAhead::Open(directory) => {
                if Directory::HOLDS_A_HANDLE {
                    self.held.let_go();
                }
                Ok(directory)
            }
            OpenedAhead::NotOpened => self.open_by_path(path, &mut scratch.opened_path, release),
        };
        let listing = directory
            .and_then(|mut directory| Ok((directory.list(&mut scratch.reader)?, directory)));
        let (mut listing, directory) = match listing {
            Ok(listed) => listed,
            Err(error) => {
                batch.reading.unreadable = Some(error);
                return;
            }
        };

        for (error, name, what) in std::mem::take(&mut listing.failures) {
            let name = name.and_then(|name| batch.reading.push_text(&name).ok());
            batch.reading.push_failure(name, what, error);
            if self.on_error == OnError::Fail {
                return;
            }
        }
        // One allocation for the names and one for the items, where growing
        // them entry by entry would take several. The targets of links are
        // not counted here.
        let entries = listing.entries.len();
        batch.reading.items.reserve(entries.min(WINDOW_ENTRIES));
        if window_end(&listing, 0) == entries {
            // One copy for all the names, where there was one for each.
            let names_at = listing.text().and_then(|text| {
                let at = u32::try_from(batch.reading.text.len()).ok()?;
                at.checked_add(u32::try_from(text.len()).ok()?)?;
                batch.reading.text.push_str(text);
                Some(at)
            });
            if names_at.is_none() {
                batch.reading.text.reserve(listing.names().len());
            }
            let within = Within {
                path,
                directory: &directory,
                listing: &listing,
                names_at,
            };
            self.read_entries(&within, 0, batch);
            // The listing's buffers serve the next directory.
            scratch.reader.spare = listing.into_buffers();
            return;
        }
        // The scans of the later windows need the path too, and they outlive
        // this call.
        let listed = Arc::new(ListedDirectory {
            path: path.to_owned(),
            directory,
            listing,
        });
        let mut start = window_end(&listed.listing, 0);
        while start < listed.listing.entries.len() {
            batch.later_windows.push(ScanJob::LaterWindow {
                listed: Arc::clone(&listed),
                start,
            });
            start = window_end(&listed.listing, start);
        }
        self.read_entries(&listed.within(), 0, batch);
    }

    // Reads the entries of the listing window that starts at `start`.
    fn read_entries(&self, within: &Within<'_>, start: usize, batch: &mut ScanBatch) {
        let end = window_end(within.listing, start);
        if end < within.listing.entries.len() {
            batch.reading.next = Some(end);
        }
        // Without a filter, and with the names in the rows as text already,
        // a regular file needs only its metadata read. That is decided once
        // for the scan, so that such a file does not go through
        // `offer_entry`.
        let files_at = within.names_at.filter(|_| self.filter.is_none());
        for place in start..end {
            let failed = batch.reading.errors.len();
            let entry = &within.listing.entries[place];
            let result = if let Some(at) = files_at.filter(|_| entry.kind == ListedKind::File) {
                self.read_file(within, entry, at, &mut batch.reading);
                Ok(())
            } else {
                self.read_entry(within, place, batch)
            };
            if let Err(error) = result {
                batch.reading.push_failure(None, "listing", error);
            }
            // Under `Fail` the walk stops at the first failure, so nothing
            // after it is read.
            if self.on_error == OnError::Fail && batch.reading.errors.len() > failed {
                break;
            }
        }
    }

    // Reads the metadata of a regular file whose name is in the rows at `at`
    // plus its place in the listing's names.
    #[inline]
    fn read_file(&self, within: &Within<'_>, listed: &ListedEntry, at: u32, reading: &mut Reading) {
        let (offset, len) = listed.span();
        let name = TextSpan {
            start: at + offset,
            len,
        };
        let stat = match self.metadata {
            Metadata::Full => within.directory.stat(listed, within.listing),
            Metadata::Kinds => Ok(reader::Stat::unread(ListedKind::File)),
        };
        match stat {
            Ok(stat) => {
                reading.items.push(ScanItem::File {
                    name,
                    size: stat.size,
                    mtime: stat.mtime,
                    mode: stat.mode,
                });
                reading.bytes += estimate(EntryKind::File, "", "") + u64::from(len);
                reading.count += 1;
            }
            Err(error) => reading.push_failure(Some(name), "metadata", error),
        }
    }

    // Opens a directory by its path, for a job that holds none. `opened` is
    // one buffer for the root joined with the path of every such directory,
    // where a new `PathBuf` would allocate for each.
    fn open_by_path(
        &self,
        path: &str,
        opened: &mut PathBuf,
        release: &mut dyn FnMut() -> bool,
    ) -> io::Result<Directory> {
        opened.clear();
        opened.push(self.root);
        opened.push(path);
        loop {
            match Directory::open_root(opened) {
                Err(error) if Directory::out_of_handles(&error) => {
                    self.held.ran_out();
                    if !release() {
                        return Err(error);
                    }
                }
                result => return result,
            }
        }
    }

    // Finds out what `listed` is and asks the filter about it. Returns its
    // name, its kind, and its metadata if that had to be read already. Returns
    // `None` if the entry is dealt with: skipped, failed or refused.
    fn offer_entry<'l>(
        &self,
        within: &Within<'l>,
        listed: &ListedEntry,
        reading: &mut Reading,
    ) -> io::Result<Option<Offered<'l>>> {
        let Within {
            path: parent,
            directory,
            listing,
            ..
        } = *within;
        let raw = listed.name(listing.names());
        let name = match listing.name_text(listed) {
            Some(name) if listed.kind != ListedKind::NonUtf8 => name,
            Some(lossy) => {
                let name = reading.push_text(lossy)?;
                reading.items.push(ScanItem::Skipped {
                    name,
                    reason: SkipReason::NonUtf8,
                });
                return Ok(None);
            }
            None => {
                let name = reading.push_text(&String::from_utf8_lossy(raw))?;
                reading.items.push(ScanItem::Skipped {
                    name,
                    reason: SkipReason::NonUtf8,
                });
                return Ok(None);
            }
        };

        // A listing without kinds costs a read of the metadata before the
        // filter is asked.
        let mut stat = None;
        let mut listed_kind = listed.kind;
        if listed_kind == ListedKind::Unknown {
            match directory.stat(listed, listing) {
                Ok(read) => {
                    listed_kind = read.kind;
                    stat = Some(read);
                }
                Err(error) => {
                    let name = reading.push_text(name)?;
                    reading.push_failure(Some(name), "kind", error);
                    return Ok(None);
                }
            }
        }
        let kind = match listed_kind {
            ListedKind::Symlink { .. } => EntryKind::Symlink,
            ListedKind::Directory => EntryKind::Directory,
            ListedKind::File => EntryKind::File,
            ListedKind::Special | ListedKind::Unknown | ListedKind::NonUtf8 => {
                let name = reading.push_text(name)?;
                reading.items.push(ScanItem::Skipped {
                    name,
                    reason: SkipReason::Special,
                });
                return Ok(None);
            }
        };
        if let Some(filter) = self.filter {
            let candidate = Candidate {
                parent,
                name,
                kind,
                listing: Listing {
                    entries: &listing.entries,
                    names: listing.names(),
                },
            };
            if !filter.keep(&candidate) {
                return Ok(None);
            }
        }
        Ok(Some(Offered {
            name,
            kind,
            listed_kind,
            stat,
        }))
    }

    // Opens the subdirectory `listed` for its job, unless too many are held.
    // A directory is opened before its metadata is read, because an open
    // directory can report its own.
    fn open_ahead(
        &self,
        directory: &Directory,
        listed: &ListedEntry,
        listing: &DirectoryListing,
    ) -> OpenedAhead {
        if Directory::HOLDS_A_HANDLE && !self.held.try_hold() {
            return OpenedAhead::NotOpened;
        }
        match directory.open_child(listed, listing) {
            Ok(child) => OpenedAhead::Open(child),
            Err(error) => {
                if Directory::HOLDS_A_HANDLE {
                    self.held.let_go();
                }
                if Directory::out_of_handles(&error) {
                    self.held.ran_out();
                    OpenedAhead::NotOpened
                } else {
                    OpenedAhead::Refused(error)
                }
            }
        }
    }

    // Reads the entry at `place` of the listing into `batch`. The error it
    // returns is one that leaves the scan unable to say which entry failed.
    fn read_entry(
        &self,
        within: &Within<'_>,
        place: usize,
        batch: &mut ScanBatch,
    ) -> io::Result<()> {
        let Within {
            directory, listing, ..
        } = *within;
        let listed: &ListedEntry = &listing.entries[place];
        let reading = &mut batch.reading;
        let jobs = &mut batch.subdirectories;
        let Some(Offered {
            name,
            kind,
            listed_kind,
            stat,
        }) = self.offer_entry(within, listed, reading)?
        else {
            return Ok(());
        };
        let name_span = match within.names_at {
            Some(at) => {
                let (start, len) = listed.span();
                TextSpan {
                    start: at + start,
                    len,
                }
            }
            None => reading.push_text(name)?,
        };

        let ahead = if kind == EntryKind::Directory {
            self.open_ahead(directory, listed, listing)
        } else {
            OpenedAhead::NotOpened
        };
        let stat = match (stat, &ahead) {
            (Some(stat), _) => Ok(stat),
            (None, _) if self.metadata == Metadata::Kinds => Ok(reader::Stat::unread(listed_kind)),
            (None, OpenedAhead::Open(child)) if Directory::STATS_ITSELF => child.stat_self(),
            // A directory that was not opened ahead still has its metadata
            // read from the directory itself. The listing's copy can be old,
            // and which copy a directory got would otherwise depend on how
            // many directories the threads held.
            (None, OpenedAhead::NotOpened | OpenedAhead::Refused(_))
                if Directory::STATS_ITSELF && kind == EntryKind::Directory =>
            {
                directory.stat_name(name)
            }
            _ => directory.stat(listed, listing),
        };
        let stat = match stat {
            Ok(stat) => stat,
            Err(error) => {
                if matches!(ahead, OpenedAhead::Open(_)) && Directory::HOLDS_A_HANDLE {
                    self.held.let_go();
                }
                reading.push_failure(Some(name_span), "metadata", error);
                return Ok(());
            }
        };

        match listed_kind {
            ListedKind::Symlink {
                directory: is_directory,
            } => {
                reading.push_symlink(
                    name_span,
                    |into| directory.read_link(listed, listing, into),
                    stat.mtime,
                    is_directory,
                )?;
            }
            ListedKind::Directory => {
                jobs.push(ScanJob::FirstWindow(ahead));
                reading.count_row(EntryKind::Directory, name, "");
                reading.items.push(ScanItem::Directory {
                    name: name_span,
                    place,
                    mtime: stat.mtime,
                    mode: stat.mode,
                });
            }
            _ => {
                reading.count_row(EntryKind::File, name, "");
                reading.items.push(ScanItem::File {
                    name: name_span,
                    size: stat.size,
                    mtime: stat.mtime,
                    mode: stat.mode,
                });
            }
        }
        Ok(())
    }
}

/// `name` inside `directory`, a path relative to the root.
pub(super) fn child_path(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        return name.to_owned();
    }
    // Sized first: `format!` would allocate once to start and again to grow.
    let mut path = String::with_capacity(directory.len() + 1 + name.len());
    path.push_str(directory);
    path.push('/');
    path.push_str(name);
    path
}

// Lowers the descriptor limit of the whole test process, which no other unit
// test opens files in.
#[cfg(all(test, target_os = "linux", not(tarseer_portable_reader)))]
mod tests {
    use std::fs::{self, File};

    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    use super::{ScanJob, ScanScratch, Scanner, WalkOptions};

    #[test]
    fn a_scan_with_no_descriptor_left_asks_for_a_release_and_goes_on() {
        let root = std::env::temp_dir().join(format!("tarseer-scan-{}", std::process::id()));
        fs::create_dir_all(root.join("inner")).unwrap();
        fs::write(root.join("file"), b"x").unwrap();

        let limit = getrlimit(Resource::Nofile);
        let lowered = Rlimit {
            current: Some(32),
            maximum: limit.maximum,
        };
        setrlimit(Resource::Nofile, lowered).unwrap();
        let mut taken = Vec::new();
        while let Ok(file) = File::open("/dev/null") {
            taken.push(file);
        }

        let scanner = Scanner::new(&root, &WalkOptions::default());
        let mut asked = 0;
        let output = scanner.scan(
            ScanJob::root(),
            "",
            &mut ScanScratch::default(),
            &mut || {
                asked += 1;
                taken.pop().is_some()
            },
        );
        drop(taken);
        setrlimit(Resource::Nofile, limit).unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(asked, 1);
        assert!(output.scan.unreadable.is_none());
        assert_eq!(output.scan.rows.items.len(), 2);
        // The one descriptor that was released went to the directory itself,
        // so its subdirectory waits for a scan that opens it by its path.
        assert_eq!(output.subdirectories.len(), 1);
    }
}
