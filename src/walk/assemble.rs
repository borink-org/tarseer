// Building a part from the rows that scans found. At a cut the walk writes
// down which rows make up the part, as a cut list. Building the part from the
// cut list needs nothing else, so any thread can do it.

use std::sync::Arc;

use error_stack::Report;

use super::scan::{DirectoryScan, ScanItem, ScanRows};
use crate::manifest::{TreePart, TreePartFull};

/// Rows that follow one another in walk order: the items `from..to` of one
/// scan, which are entries of one directory.
pub(super) struct RowRange {
    pub rows: Arc<ScanRows>,
    pub from: usize,
    pub to: usize,
    /// How many directories lie between the root and these entries.
    pub depth: usize,
    /// How many of the items are rows. The others are entries the walk
    /// skipped.
    pub count: usize,
}

impl RowRange {
    /// Splits off the first `count` rows. `self` keeps the rest.
    pub fn split_off_front(&mut self, count: usize) -> Self {
        let mut seen = 0;
        let mut at = self.from;
        while seen < count {
            seen += usize::from(self.rows.items[at].is_row());
            at += 1;
        }
        let front = Self {
            rows: Arc::clone(&self.rows),
            from: self.from,
            to: at,
            depth: self.depth,
            count,
        };
        self.from = at;
        self.count -= count;
        front
    }
}

/// A whole subtree that the walk took in as one unit.
pub(super) struct WholeSubtree {
    /// The scans of the subtree's directories in walk order, that of its own
    /// root first. The row of that root is not among their items: the scan of
    /// its parent found it.
    pub scans: Vec<DirectoryScan>,
    /// How many directories lie between the root of the walk and the entries
    /// of the subtree's root.
    pub depth: usize,
    /// How many rows the subtree holds.
    pub count: usize,
}

/// Where rows that follow one another in walk order come from: a range of
/// one scan, or a whole subtree.
pub(super) enum RowSource {
    Range(RowRange),
    Subtree(WholeSubtree),
}

impl RowSource {
    pub fn count(&self) -> usize {
        match self {
            Self::Range(range) => range.count,
            Self::Subtree(subtree) => subtree.count,
        }
    }

    /// The depth of the first row.
    pub fn depth(&self) -> usize {
        match self {
            Self::Range(range) => range.depth,
            Self::Subtree(subtree) => subtree.depth,
        }
    }
}

/// Everything a part is built from. A cut writes it down.
pub(super) struct CutList {
    /// The names of the open directories above the first row, from the root
    /// down.
    pub stem: Vec<String>,
    /// The part's rows, in walk order.
    pub sources: Vec<RowSource>,
}

impl CutList {
    /// Builds the part.
    pub fn build_part(&self) -> Result<TreePart, Report<TreePartFull>> {
        // The rows are counted first, so that the part is allocated once and
        // never grows.
        let mut room = Room {
            bytes: self.stem.iter().map(String::len).sum(),
            ..Room::default()
        };
        for source in &self.sources {
            match source {
                RowSource::Range(range) => room.add(&range.rows, range.from..range.to),
                RowSource::Subtree(subtree) => {
                    for scan in &subtree.scans {
                        room.add(&scan.rows, scan.items.clone());
                    }
                }
            }
        }
        let mut part = TreePart::with_capacity(
            room.directories,
            room.files,
            room.symlinks,
            self.stem.len(),
            room.bytes,
        );
        for name in &self.stem {
            part.push_stem(name)?;
        }
        // The node of the directory that holds the rows of each depth.
        let mut nodes: Vec<u32> = (0..=self.stem.len())
            .map(|node| u32::try_from(node).expect("stem depth fits a u32"))
            .collect();

        for source in &self.sources {
            match source {
                RowSource::Range(range) => {
                    for item in &range.rows.items[range.from..range.to] {
                        push_item(&mut part, &mut nodes, &range.rows, item, range.depth)?;
                    }
                }
                RowSource::Subtree(subtree) => push_subtree(&mut part, &mut nodes, subtree)?,
            }
        }
        Ok(part)
    }
}

// The room a part's rows take: how many there are of each kind, and the
// bytes of their text.
#[derive(Default)]
struct Room {
    directories: usize,
    files: usize,
    symlinks: usize,
    bytes: usize,
}

impl Room {
    fn add(&mut self, rows: &ScanRows, items: std::ops::Range<usize>) {
        for item in &rows.items[items] {
            match *item {
                ScanItem::Directory { name, .. } => {
                    self.directories += 1;
                    self.bytes += name.len();
                }
                ScanItem::File { name, .. } => {
                    self.files += 1;
                    self.bytes += name.len();
                }
                ScanItem::Symlink { name, target, .. } => {
                    self.symlinks += 1;
                    self.bytes += name.len() + target.len();
                }
                ScanItem::Skipped { .. } | ScanItem::Failed { .. } => {}
            }
        }
    }
}

// Adds `item`, an entry of the directory at `depth`, to `part`. Returns `true`
// if it is a directory.
fn push_item(
    part: &mut TreePart,
    nodes: &mut Vec<u32>,
    rows: &ScanRows,
    item: &ScanItem,
    depth: usize,
) -> Result<bool, Report<TreePartFull>> {
    let parent = nodes[depth];
    match *item {
        ScanItem::Directory {
            name, mtime, mode, ..
        } => {
            let node = part.push_directory(parent, rows.text(name), mtime, mode)?;
            nodes.truncate(depth + 1);
            nodes.push(node);
            return Ok(true);
        }
        ScanItem::File {
            name,
            size,
            mtime,
            mode,
        } => part.push_file(parent, rows.text(name), size, mtime, mode)?,
        ScanItem::Symlink {
            name,
            target,
            mtime,
            directory,
        } => part.push_symlink(parent, rows.text(name), rows.text(target), mtime, directory)?,
        ScanItem::Skipped { .. } | ScanItem::Failed { .. } => {}
    }
    Ok(false)
}

// Adds the rows of a whole subtree in walk order. Its scans are in the order
// in which the walk would enter their directories, so the scan of a directory
// is the next one that has not been read. The function does not recurse,
// because a subtree may be very deep.
fn push_subtree(
    part: &mut TreePart,
    nodes: &mut Vec<u32>,
    subtree: &WholeSubtree,
) -> Result<(), Report<TreePartFull>> {
    // The directories being read. Each has the index of its scan, the next
    // item of that scan, and its depth.
    let first = subtree.scans.first().map_or(0, |scan| scan.items.start);
    let mut open = vec![(0, first, subtree.depth)];
    let mut unread = 1;
    while let Some((index, next, depth)) = open.last_mut() {
        let scan = &subtree.scans[*index];
        let Some(item) = scan.items.contains(next).then(|| &scan.rows.items[*next]) else {
            // A later listing window of a large directory is a scan of its
            // own.
            if scan.next.is_some() {
                (*index, *next) = (unread, subtree.scans[unread].items.start);
                unread += 1;
            } else {
                open.pop();
            }
            continue;
        };
        *next += 1;
        let depth = *depth;
        if push_item(part, nodes, &scan.rows, item, depth)? {
            open.push((unread, subtree.scans[unread].items.start, depth + 1));
            unread += 1;
        }
    }
    Ok(())
}
