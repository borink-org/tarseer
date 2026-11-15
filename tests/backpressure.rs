//! How far `write_frames` lets the walk get ahead of a slow sink or encoder:
//! twice as many parts as it has encoder threads.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use common::TempDir;
use error_stack::Report;
use tarseer::WalkOptions;
use tarseer::frames::{Codec, Encoder, FrameKind, ReadError, WriteError, write_frames};

const ENCODERS: usize = 2;
/// The most parts that are queued, being encoded, waiting for an earlier part
/// or with the sink.
const IN_FLIGHT: usize = 2 * ENCODERS;
const PARTS: usize = 100;

/// One directory of `PARTS` files, from `f000` on. At a budget of 1 each file
/// is a part of its own.
fn one_file_parts(tag: &str) -> (TempDir, WalkOptions<'static>) {
    let temp_dir = TempDir::new(tag);
    for index in 0..PARTS {
        std::fs::write(temp_dir.path().join(format!("f{index:03}")), b"x").unwrap();
    }
    let options = WalkOptions {
        budget: 1,
        ..WalkOptions::default()
    };
    (temp_dir, options)
}

/// The number in the first file name that `line` holds. For the JSON of a
/// part that is the part's number. The index names every part's file, so for
/// the index it is 0.
fn first_file_number(line: &[u8]) -> usize {
    let name = line
        .windows(6)
        .find(|text| text.starts_with(b"\"f") && text.ends_with(b"\""))
        .expect("a file name in every line");
    std::str::from_utf8(&name[2..5]).unwrap().parse().unwrap()
}

/// The number of lines encoded so far.
#[derive(Default)]
struct Encoded {
    lines: Mutex<usize>,
    one_more: Condvar,
}

impl Encoded {
    fn count_one(&self) {
        *self.lines.lock().unwrap() += 1;
        self.one_more.notify_all();
    }

    /// Waits until `lines` lines are encoded. Returns how many are by then.
    fn wait_for(&self, lines: usize) -> usize {
        *self
            .one_more
            .wait_while(self.lines.lock().unwrap(), |count| *count < lines)
            .unwrap()
    }
}

/// Copies each line as its frame, and counts the lines.
#[derive(Clone, Default)]
struct Counting(Arc<Encoded>);

impl Codec for Counting {
    fn encoder(&self) -> Result<Box<dyn Encoder>, Report<WriteError>> {
        Ok(Box::new(self.clone()))
    }

    fn decode(&self, frame: &[u8]) -> Result<Vec<u8>, Report<ReadError>> {
        Ok(frame.to_vec())
    }
}

impl Encoder for Counting {
    fn encode(&mut self, raw: &[u8], frame: &mut Vec<u8>) -> Result<(), Report<WriteError>> {
        frame.clear();
        frame.extend_from_slice(raw);
        self.0.count_one();
        Ok(())
    }
}

// The sink keeps each part until every part that may be in flight with it is
// encoded. The walk hands out no further part before the sink returns, so
// that is all the sink finds encoded. A walk that went on would have encoded
// more by the time the sink looks.
#[test]
fn a_sink_that_keeps_a_part_stops_the_walk_at_twice_the_encoders_parts() {
    let (temp_dir, options) = one_file_parts("backpressure-sink");
    let codec = Counting::default();
    let mut most_in_flight = 0;
    let index = write_frames(temp_dir.path(), &options, &codec, ENCODERS, &mut |frame| {
        if let FrameKind::Part(part) = frame.kind {
            let encoded = codec.0.wait_for((part + IN_FLIGHT).min(PARTS));
            most_in_flight = most_in_flight.max(encoded - part);
        }
        Ok(())
    })
    .unwrap();

    assert_eq!(index.parts.len(), PARTS);
    assert_eq!(most_in_flight, IN_FLIGHT);
}

/// Counts as [`Counting`] does. The encoder of the first part returns only
/// when every part that may be in flight with it is encoded. Until then each
/// encoder records the number of the part it is given.
#[derive(Clone)]
struct KeepsFirstPart {
    counting: Counting,
    first_part_kept: Arc<AtomicBool>,
    furthest_meanwhile: Arc<AtomicUsize>,
}

impl Codec for KeepsFirstPart {
    fn encoder(&self) -> Result<Box<dyn Encoder>, Report<WriteError>> {
        Ok(Box::new(self.clone()))
    }

    fn decode(&self, frame: &[u8]) -> Result<Vec<u8>, Report<ReadError>> {
        Ok(frame.to_vec())
    }
}

impl Encoder for KeepsFirstPart {
    fn encode(&mut self, raw: &[u8], frame: &mut Vec<u8>) -> Result<(), Report<WriteError>> {
        let part = first_file_number(raw);
        if self.first_part_kept.load(Ordering::SeqCst) {
            self.furthest_meanwhile.fetch_max(part, Ordering::SeqCst);
        }
        self.counting.encode(raw, frame)?;
        // The index comes when the first part has long been let go.
        if part == 0 && self.first_part_kept.load(Ordering::SeqCst) {
            self.counting.0.wait_for(IN_FLIGHT);
            self.first_part_kept.store(false, Ordering::SeqCst);
        }
        Ok(())
    }
}

// No later part reaches the sink before the first, so the parts that the
// other encoder finishes stay in flight. The walk stops as it does for a sink
// that keeps the first part. A walk that went on would give the other encoder
// a further part while the first is still kept.
#[test]
fn an_encoder_that_keeps_the_first_part_stops_the_walk_at_twice_the_encoders_parts() {
    let (temp_dir, options) = one_file_parts("backpressure-encoder");
    let codec = KeepsFirstPart {
        counting: Counting::default(),
        first_part_kept: Arc::new(AtomicBool::new(true)),
        furthest_meanwhile: Arc::default(),
    };
    let index = write_frames(temp_dir.path(), &options, &codec, ENCODERS, &mut |_| Ok(())).unwrap();

    assert_eq!(index.parts.len(), PARTS);
    assert_eq!(
        codec.furthest_meanwhile.load(Ordering::SeqCst),
        IN_FLIGHT - 1
    );
}

/// Panics on the first part.
struct PanicsOnFirstPart;

impl Codec for PanicsOnFirstPart {
    fn encoder(&self) -> Result<Box<dyn Encoder>, Report<WriteError>> {
        Ok(Box::new(Self))
    }

    fn decode(&self, _: &[u8]) -> Result<Vec<u8>, Report<ReadError>> {
        unreachable!("the test decodes nothing")
    }
}

impl Encoder for PanicsOnFirstPart {
    fn encode(&mut self, raw: &[u8], frame: &mut Vec<u8>) -> Result<(), Report<WriteError>> {
        assert_ne!(first_file_number(raw), 0, "the encoder gives up");
        frame.clear();
        frame.extend_from_slice(raw);
        Ok(())
    }
}

// The first part never leaves, so the walk comes to wait for a part to
// leave. It would wait for ever if the panic did not end the write.
#[test]
#[should_panic(expected = "a scoped thread panicked")]
fn a_panic_in_an_encoder_ends_a_write_whose_walk_waits_for_room() {
    let (temp_dir, options) = one_file_parts("backpressure-panic");
    let _ = write_frames(
        temp_dir.path(),
        &options,
        &PanicsOnFirstPart,
        ENCODERS,
        &mut |_| Ok(()),
    );
}
