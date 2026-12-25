//! Two crashes in a row. A process is killed at some write of a commit, where
//! the kernel still holds every write it made. The next process opens the
//! journal, and the power fails at some step of that open. The disk then holds
//! everything up to the last flush, and any part of the writes since. Every
//! such disk must open and hold every batch that was reported, whole.
//!
//! A disk here is simulated. It keeps what is flushed apart from what is only
//! written, so a missing flush shows as a journal that does not open.
//!
//! A sample runs by default. For more, in release:
//!
//! `MYKO_JOURNAL_DOUBLE_CRASHES=30000 cargo test --release -p myko-journal-redb --test power -- --nocapture`

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{
    io::Error,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use myko_entry::Sequence;
use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{OpenError, Options, RedbJournal, StorageBackend};

const CRASHES: &str = "MYKO_JOURNAL_DOUBLE_CRASHES";
const SEED: &str = "MYKO_JOURNAL_CRASH_SEED";
/// The least a disk writes whole.
const SECTOR: usize = 512;

#[derive(Debug, Clone)]
enum Step {
    Write(usize, Vec<u8>),
    SetLen(usize),
    Flush,
}

fn index(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// Applies a write or a new length. Bytes written past the end are lost, as
/// they are when the longer length did not reach the disk.
fn apply(bytes: &mut Vec<u8>, step: &Step) {
    match step {
        Step::Write(at, data) => {
            let end = (at + data.len()).min(bytes.len());
            if *at < end {
                bytes[*at..end].copy_from_slice(&data[..end - at]);
            }
        }
        Step::SetLen(len) => bytes.resize(*len, 0),
        Step::Flush => {}
    }
}

/// What the disk holds for certain, and what it was only told.
#[derive(Debug, Clone, Default)]
struct Platter {
    flushed: Vec<u8>,
    pending: Vec<Step>,
}

impl Platter {
    fn take(&mut self, step: &Step) {
        if matches!(step, Step::Flush) {
            for step in self.pending.drain(..) {
                apply(&mut self.flushed, &step);
            }
        } else {
            self.pending.push(step.clone());
        }
    }

    /// The disk as a killed process leaves it: the kernel has every write.
    fn after_kill(&self) -> Vec<u8> {
        let mut bytes = self.flushed.clone();
        for step in &self.pending {
            apply(&mut bytes, step);
        }
        bytes
    }

    /// The disk after the power fails: a random part of the pending writes, in
    /// a random order, some of them torn between sectors.
    fn after_power_loss(&self, rng: &mut Rng) -> Vec<u8> {
        let mut bytes = self.flushed.clone();
        let keep = rng.below(5);
        let mut kept: Vec<Step> = Vec::new();
        for step in &self.pending {
            if rng.below(4) >= keep {
                continue;
            }
            match step {
                Step::Write(at, data) if data.len() > SECTOR && rng.below(4) == 0 => {
                    for (part, sector) in data.chunks(SECTOR).enumerate() {
                        if rng.below(2) == 0 {
                            kept.push(Step::Write(at + part * SECTOR, sector.to_vec()));
                        }
                    }
                }
                step => kept.push(step.clone()),
            }
        }
        if rng.below(2) == 0 {
            for at in (1..kept.len()).rev() {
                kept.swap(at, rng.below(at + 1));
            }
        }
        for step in &kept {
            apply(&mut bytes, step);
        }
        bytes
    }
}

/// Storage that notes every step it is asked for.
#[derive(Debug, Clone)]
struct Noted {
    now: common::Memory,
    steps: Arc<Mutex<Vec<Step>>>,
}

impl Noted {
    fn of(bytes: Vec<u8>) -> Self {
        Self {
            now: common::Memory::of(bytes),
            steps: Arc::default(),
        }
    }

    fn steps(&self) -> MutexGuard<'_, Vec<Step>> {
        self.steps.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl StorageBackend for Noted {
    fn len(&self) -> Result<u64, Error> {
        self.now.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        self.now.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), Error> {
        self.steps().push(Step::SetLen(index(len)));
        self.now.set_len(len)
    }
    fn sync_data(&self) -> Result<(), Error> {
        self.steps().push(Step::Flush);
        Ok(())
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.steps().push(Step::Write(index(offset), data.to_vec()));
        self.now.write(offset, data)
    }
}

/// A small generator with a fixed seed, so a failing run repeats.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(bound).unwrap_or(u64::MAX)).unwrap_or(0)
    }
}

/// The disk after one kill.
struct Killed {
    platter: Platter,
    /// The open after this kill takes the newer commit from the spare.
    on_newer: bool,
    /// The tops before and after the batch the kill fell in.
    reported: u64,
    begun: u64,
}

struct Run {
    chain: common::Chain,
    /// The records at each number, from 1.
    places: Vec<Record>,
    kills: Vec<Killed>,
}

/// Commits batches, closes the journal, and keeps the disk as a kill after
/// each single step leaves it.
fn run() -> Run {
    let sizes = [1, 1, 40, 1, 3, 200, 1];
    let chain = common::Chain::new(9);
    let mut places = vec![chain.record(&chain.founding, Shelf::Accepted)];
    let mut previous = chain.founding.clone();
    for salt in 1..sizes.iter().sum::<u64>() {
        previous = chain.after(&previous, salt);
        places.push(chain.record(&previous, Shelf::Accepted));
    }
    let noted = Noted::of(Vec::new());
    let mut platter = Platter::default();
    let mut kills = Vec::new();
    let mut journal = opened(noted.clone()).unwrap_or_else(|error| panic!("{error}"));
    for step in noted.steps().drain(..) {
        platter.take(&step);
    }
    let mut film = |reported: u64, begun: u64| {
        for step in noted.steps().drain(..) {
            platter.take(&step);
            let disk = Noted::of(platter.after_kill());
            drop(opened(disk.clone()));
            let on_newer = took_newer(&disk.steps()).is_some();
            kills.push(Killed {
                platter: platter.clone(),
                on_newer,
                reported,
                begun,
            });
        }
    };
    let mut top = 0;
    for size in sizes {
        let batch = places[index(top)..index(top + size)].to_vec();
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
        film(top, top + size);
        top += size;
    }
    drop(journal);
    film(top, top);
    Run {
        chain,
        places,
        kills,
    }
}

fn opened(backend: impl StorageBackend) -> Result<RedbJournal, OpenError> {
    RedbJournal::open_backend(backend, Options::default())
}

/// Opens `bytes` and checks that they hold every reported batch, whole, and
/// no part of another. `least` is the lowest top that is right.
fn check(run: &Run, killed: &Killed, least: u64, bytes: Vec<u8>) -> Result<(), String> {
    let journal = opened(common::Memory::of(bytes)).map_err(|error| error.to_string())?;
    let chain = run.chain.founding.header().chain();
    let top = journal
        .top(&chain)
        .map_err(|error| error.to_string())?
        .map_or(0, Sequence::get);
    if top < least || (top != killed.reported && top != killed.begun) {
        return Err(format!("top {top}, and {least} was reported"));
    }
    for (number, want) in (1_u64..).zip(&run.places) {
        let number = Sequence::new(number).unwrap_or_else(|| panic!("number zero"));
        let found = journal
            .at(&chain, number)
            .map_err(|error| error.to_string())?;
        let want = if number.get() <= top {
            std::slice::from_ref(want)
        } else {
            &[]
        };
        if found != want {
            return Err(format!("number {} is not right", number.get()));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Tally {
    crashes: usize,
    /// Second crashes in an open that took the newer commit from the spare.
    on_newer: usize,
    failures: Vec<String>,
}

/// Where `open` wrote the bit that takes the newer commit, if it did.
fn took_newer(steps: &[Step]) -> Option<usize> {
    steps
        .iter()
        .position(|step| matches!(step, Step::Write(9, data) if data.len() == 1))
}

/// Runs `wanted` double crashes. With `skip_flush`, the flush that `open`
/// makes before it writes the bit does nothing, which is `open` without it.
///
/// Few kills leave a newer commit in the spare slot, so a random kill seldom
/// does. Every other kill is one of those, whatever the seed.
fn crash_twice(run: &Run, wanted: usize, seed: u64, skip_flush: bool) -> Tally {
    let mut rng = Rng(seed);
    let mut tally = Tally::default();
    let on_newer: Vec<usize> = (0..run.kills.len())
        .filter(|at| run.kills[*at].on_newer)
        .collect();
    assert!(!on_newer.is_empty(), "no kill leaves a newer commit");
    for turn in 0_usize.. {
        if tally.crashes >= wanted {
            break;
        }
        let at = if skip_flush || turn.is_multiple_of(2) {
            on_newer[rng.below(on_newer.len())]
        } else {
            rng.below(run.kills.len())
        };
        let killed = &run.kills[at];
        let disk = Noted::of(killed.platter.after_kill());
        let journal = opened(disk.clone())
            .unwrap_or_else(|error| panic!("the open after a kill at step {at}: {error}"));
        // What the journal says once it is open is relied on from then on.
        let told = journal
            .top(&run.chain.founding.header().chain())
            .unwrap_or_else(|error| panic!("{error}"))
            .map_or(0, Sequence::get);
        let mut steps = std::mem::take(&mut *disk.steps());
        drop(journal);
        let bit = took_newer(&steps);
        if skip_flush {
            let bit = bit.unwrap_or_else(|| panic!("the kill at step {at} left no newer commit"));
            let skipped = steps.remove(bit - 1);
            assert!(matches!(skipped, Step::Flush), "no flush before the bit");
        }
        let mut platter = killed.platter.clone();
        for done in 0..=steps.len() {
            let least = if done == steps.len() {
                told
            } else {
                killed.reported
            };
            // Without its flush, the bit can reach the disk before what it
            // stands for only while it is written and not flushed.
            let exposed = skip_flush && bit == Some(done);
            for _ in 0..if exposed { 24 } else { 4 } {
                let bytes = platter.after_power_loss(&mut rng);
                tally.crashes += 1;
                tally.on_newer += usize::from(bit.is_some());
                if let Err(why) = check(run, killed, least, bytes) {
                    tally.failures.push(format!(
                        "killed at step {at} of {}, power lost after step {done} of {} of the \
                         open: {why}",
                        run.kills.len(),
                        steps.len()
                    ));
                }
            }
            if let Some(step) = steps.get(done) {
                platter.take(step);
            }
        }
    }
    tally
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(default)
}

#[test]
fn a_power_loss_in_the_open_after_a_kill_loses_nothing() {
    let wanted = index(setting(CRASHES, 600));
    let seed = setting(SEED, 0x1d87_2b41_9e3f_a6c5);
    let run = run();
    let tally = crash_twice(&run, wanted, seed, false);
    println!(
        "{} double crashes over {} kills, {} in an open that took the newer commit, {} failed",
        tally.crashes,
        run.kills.len(),
        tally.on_newer,
        tally.failures.len()
    );
    assert!(
        tally.failures.is_empty(),
        "{} of {} failed, the first: {}",
        tally.failures.len(),
        tally.crashes,
        tally.failures[0]
    );
    assert!(tally.on_newer > 0, "no open took the newer commit");

    // The same crashes find the fault when the flush before the bit is gone.
    let without = crash_twice(&run, wanted, seed, true);
    println!(
        "without the flush: {} double crashes, {} failed",
        without.crashes,
        without.failures.len()
    );
    assert!(
        !without.failures.is_empty(),
        "these crashes do not see a missing flush"
    );
}

/// Storage whose flush fails once `flushes` of them are used up.
#[derive(Debug, Clone)]
struct Failing {
    now: common::Memory,
    flushes: Arc<Mutex<usize>>,
}

impl StorageBackend for Failing {
    fn len(&self) -> Result<u64, Error> {
        self.now.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        self.now.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), Error> {
        self.now.set_len(len)
    }
    fn sync_data(&self) -> Result<(), Error> {
        let mut left = self.flushes.lock().unwrap_or_else(PoisonError::into_inner);
        *left = left
            .checked_sub(1)
            .ok_or_else(|| Error::other("the disk failed"))?;
        drop(left);
        Ok(())
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.now.write(offset, data)
    }
}

/// When the flush fails, `open` refuses with its own error and the bit stays.
/// A failure at any later flush refuses too, and a later open on a disk that
/// works finds the newer commit.
#[test]
fn an_open_that_cannot_flush_refuses_and_leaves_the_bit() {
    let run = run();
    let mut tried = 0;
    for killed in &run.kills {
        let bytes = killed.platter.after_kill();
        let disk = Noted::of(bytes.clone());
        drop(opened(disk.clone()));
        let steps = disk.steps().clone();
        let Some(bit) = took_newer(&steps) else {
            continue;
        };
        // The bit is on the disk before anything relies on it.
        assert!(matches!(steps.get(bit + 1), Some(Step::Flush)));
        tried += 1;
        for flushes in 0.. {
            let now = common::Memory::of(bytes.clone());
            let disk = Failing {
                now: now.clone(),
                flushes: Arc::new(Mutex::new(flushes)),
            };
            let result = opened(disk).map(drop);
            if result.is_ok() {
                assert!(flushes >= 2, "the open flushed only {flushes} times");
                break;
            }
            assert!(
                matches!(result, Err(OpenError::NotDurable(_))),
                "flush {flushes}: {result:?}"
            );
            if flushes == 0 {
                assert!(*now.bytes() == bytes, "the refused storage changed");
            }
            let left = now.bytes().clone();
            check(&run, killed, killed.begun, left)
                .unwrap_or_else(|why| panic!("after flush {flushes} failed: {why}"));
        }
    }
    assert!(tried > 0, "no kill left a newer commit in the spare slot");
}
