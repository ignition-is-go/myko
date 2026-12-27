//! The order in which entries were stored, kept in a redb journal.
//!
//! A position is in the commit that stores its entry. So a disk that a crash
//! left, at any step of any commit, holds the entries of a batch with their
//! positions or holds neither.
//!
//! A sample of power losses runs by default. For more, in release:
//!
//! `MYKO_JOURNAL_ORDER_LOSSES=40 cargo test --release -p myko-journal-redb --test order`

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

use myko_entry::{Entry, EntryId};
use myko_journal::{Journal, Note, Ordered, Position, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal, StorageBackend};

#[test]
fn the_redb_journal_keeps_the_order_of_its_entries() -> Result<(), String> {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let open = || {
        RedbJournal::open(&path, Options::default())
            .unwrap_or_else(|error| panic!("the journal did not open: {error}"))
    };
    myko_journal::order_conformance(open, |journal| {
        drop(journal);
        open()
    })?;
    myko_journal::order_conformance(
        || {
            RedbJournal::open_backend(redb::backends::InMemoryBackend::new(), Options::default())
                .unwrap_or_else(|error| panic!("the journal did not open: {error}"))
        },
        |journal| journal,
    )
}

#[derive(Debug, Clone)]
enum Step {
    Write(usize, Vec<u8>),
    SetLen(usize),
    Flush,
}

fn count(of: usize) -> u64 {
    u64::try_from(of).unwrap_or(u64::MAX)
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

/// Storage that notes every step it is asked for, and can fail one.
#[derive(Debug, Clone)]
struct Noted {
    now: common::Memory,
    steps: Arc<Mutex<Vec<Step>>>,
    /// The steps that still work, when one is to fail.
    fails_after: Arc<Mutex<Option<usize>>>,
}

impl Noted {
    fn of(bytes: Vec<u8>) -> Self {
        Self {
            now: common::Memory::of(bytes),
            steps: Arc::default(),
            fails_after: Arc::default(),
        }
    }

    fn steps(&self) -> MutexGuard<'_, Vec<Step>> {
        self.steps.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arm(&self, after: Option<usize>) {
        *self
            .fails_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = after;
    }

    fn take(&self, step: Step) -> Result<(), Error> {
        let mut left = self
            .fails_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let fails = *left == Some(0);
        *left = left.and_then(|left| left.checked_sub(1));
        drop(left);
        if fails {
            return Err(Error::other("the disk failed"));
        }
        self.steps().push(step);
        Ok(())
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
        self.take(Step::SetLen(index(len)))?;
        self.now.set_len(len)
    }
    fn sync_data(&self) -> Result<(), Error> {
        self.take(Step::Flush)
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.take(Step::Write(index(offset), data.to_vec()))?;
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

fn opened(disk: impl StorageBackend) -> Ordered<RedbJournal> {
    let journal = RedbJournal::open_backend(disk, Options::default())
        .unwrap_or_else(|error| panic!("the journal did not open: {error}"));
    let mut journal = Ordered::new(journal);
    journal
        .start()
        .unwrap_or_else(|error| panic!("the journal did not start: {error}"));
    journal
}

/// What `journal` gives for the positions from 1 on.
fn order(journal: &Ordered<RedbJournal>) -> Vec<EntryId> {
    let mut found = Vec::new();
    loop {
        let at = Position::new(count(found.len()) + 1).unwrap_or_else(|| panic!("position 0"));
        let record = journal
            .at_position(at)
            .unwrap_or_else(|error| panic!("{error}"));
        let Some(record) = record else {
            return found;
        };
        found.push(record.header().id());
    }
}

/// Batches of two chains whose entries come in turns, so that the order of
/// their chains is not the order in which they were stored. One batch holds a
/// second entry for a place.
fn batches() -> Vec<Vec<Record>> {
    let chains = [common::Chain::new(9), common::Chain::new(10)];
    let mut heads: Vec<Entry> = chains.iter().map(|chain| chain.founding.clone()).collect();
    let mut all = vec![
        chains[1].record(&heads[1], Shelf::Accepted),
        chains[0].record(&heads[0], Shelf::Accepted),
    ];
    let mut twin = None;
    for salt in 1..=60_u64 {
        let which = usize::from(salt % 3 == 0);
        if salt == 20 {
            let other = chains[which].after(&heads[which], 1_000);
            twin = Some(chains[which].record(&other, Shelf::Held));
        }
        let next = if salt % 7 == 0 {
            chains[which].sized_after(&heads[which], salt, 3_000)
        } else {
            chains[which].after(&heads[which], salt)
        };
        all.push(chains[which].record(&next, Shelf::Accepted));
        heads[which] = next;
        if salt == 30
            && let Some(twin) = twin.take()
        {
            all.push(twin);
        }
    }
    let mut batches = Vec::new();
    let mut rest = all.as_slice();
    for size in [1, 2, 1, 9, 1, 25, 3].into_iter().cycle() {
        if rest.is_empty() {
            break;
        }
        let (batch, after) = rest.split_at(size.min(rest.len()));
        batches.push(batch.to_vec());
        rest = after;
    }
    batches
}

struct Film {
    steps: Vec<Step>,
    /// The steps that made the empty journal.
    made: usize,
    /// After each commit: the steps so far, and the entries so far.
    commits: Vec<(usize, usize)>,
    expected: Vec<EntryId>,
}

/// Commits every batch and keeps each step the disk was asked for.
fn film() -> Film {
    let disk = Noted::of(Vec::new());
    let mut journal = opened(disk.clone());
    let mut commits = vec![(disk.steps().len(), 0)];
    let mut expected = Vec::new();
    for batch in batches() {
        let told = journal
            .stage(&batch)
            .unwrap_or_else(|error| panic!("{error}"));
        for (record, told) in batch.iter().zip(told) {
            expected.push(record.header().id());
            assert_eq!(told.get(), count(expected.len()));
        }
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
        commits.push((disk.steps().len(), expected.len()));
    }
    assert_eq!(order(&journal), expected);
    drop(journal);
    let steps = disk.steps().clone();
    Film {
        steps,
        made: commits[0].0,
        commits,
        expected,
    }
}

impl Film {
    /// The counts of entries that a disk may hold after `steps` steps: what
    /// was reported before them, or the batch that was being stored too.
    fn allowed(&self, steps: usize) -> (usize, usize) {
        let after = self.commits.partition_point(|(end, _)| *end <= steps);
        let reported = self.commits[after.saturating_sub(1)].1;
        let begun = self
            .commits
            .get(after)
            .map_or(reported, |(_, count)| *count);
        (reported, begun)
    }

    /// Opens `bytes`. The order must be that of the batches the disk holds,
    /// and each entry it holds must have a position.
    fn check(&self, steps: usize, bytes: Vec<u8>) -> Result<(), String> {
        let (reported, begun) = self.allowed(steps);
        let journal = RedbJournal::open_backend(common::Memory::of(bytes), Options::default())
            .map_err(|error| format!("the journal did not open: {error}"))?;
        let notes = |journal: &RedbJournal| -> Result<Vec<Note>, String> {
            journal.notes().map_err(|error| error.to_string())
        };
        let before = notes(&journal)?;
        let mut journal = Ordered::new(journal);
        journal.start().map_err(|error| error.to_string())?;
        if notes(journal.inner())? != before {
            return Err("an entry was on the disk without its position".to_owned());
        }
        let found = order(&journal);
        if found.len() != reported && found.len() != begun {
            return Err(format!(
                "{} entries have a position, and {reported} or {begun} are right",
                found.len()
            ));
        }
        if found != self.expected[..found.len()] {
            return Err("the order is not the one in which the entries were stored".to_owned());
        }
        let held: usize = journal
            .chains()
            .map_err(|error| error.to_string())?
            .iter()
            .map(|chain| {
                let top = journal
                    .top(chain)
                    .ok()
                    .flatten()
                    .map_or(0, myko_entry::Sequence::get);
                (1..=top)
                    .filter_map(myko_entry::Sequence::new)
                    .map(|number| journal.at(chain, number).map_or(0, |held| held.len()))
                    .sum::<usize>()
            })
            .sum();
        if held != found.len() {
            return Err(format!(
                "the disk holds {held} entries and {} positions",
                found.len()
            ));
        }
        Ok(())
    }
}

/// A process is killed after each single step of every commit. The kernel has
/// every write it made. The disk holds each batch with its positions, or
/// neither.
#[test]
fn a_kill_between_any_two_steps_leaves_entries_and_positions_together() {
    let film = film();
    let mut bytes = Vec::new();
    let mut failures = Vec::new();
    for (done, step) in film.steps.iter().enumerate() {
        // The steps before the first commit make the file, and a file that
        // is half made is not a journal.
        if done >= film.made
            && let Err(error) = film.check(done, bytes.clone())
        {
            failures.push(format!("after {done} steps: {error}"));
        }
        apply(&mut bytes, step);
    }
    if let Err(error) = film.check(film.steps.len(), bytes) {
        failures.push(format!("at the end: {error}"));
    }
    assert!(failures.is_empty(), "{failures:#?}");
    println!("{} kills", film.steps.len() + 1 - film.made);
}

fn setting(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// The power fails after each single step of every commit. The disk holds
/// what was flushed and any part of the writes since, in any order, some torn
/// between sectors.
#[test]
fn a_power_loss_between_any_two_steps_leaves_entries_and_positions_together() {
    const SECTOR: usize = 512;
    let film = film();
    let losses = setting("MYKO_JOURNAL_ORDER_LOSSES", 3);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut flushed = Vec::new();
    let mut pending: Vec<&Step> = Vec::new();
    let mut failures = Vec::new();
    let mut count = 0_usize;
    for (done, step) in film.steps.iter().enumerate() {
        if matches!(step, Step::Flush) {
            for step in std::mem::take(&mut pending) {
                apply(&mut flushed, step);
            }
            continue;
        }
        pending.push(step);
        if done < film.made {
            continue;
        }
        for _ in 0..losses {
            let mut bytes = flushed.clone();
            let keep = rng.below(5);
            let mut kept: Vec<Step> = Vec::new();
            for step in &pending {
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
                    step => kept.push((*step).clone()),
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
            count += 1;
            if let Err(error) = film.check(done + 1, bytes) {
                failures.push(format!("after {} steps: {error}", done + 1));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    println!("{count} power losses");
}

/// Each step of a commit fails in turn. The handle that failed, and one that
/// opens the disk after it, give the entries the positions they were told.
#[test]
fn a_commit_that_fails_at_any_step_keeps_the_positions_it_gave() {
    let batches = batches();
    let (first, rest) = batches.split_at(3);
    let batch: Vec<Record> = rest.iter().take(2).flatten().cloned().collect();
    let mut steps = 0;
    for reopens in [false, true] {
        for fails_at in 0.. {
            let disk = Noted::of(Vec::new());
            let mut journal = opened(disk.clone());
            for batch in first {
                journal
                    .commit(batch.clone())
                    .unwrap_or_else(|error| panic!("{error}"));
            }
            let before = order(&journal);
            let told = journal
                .stage(&batch)
                .unwrap_or_else(|error| panic!("{error}"));
            disk.arm(Some(fails_at));
            let failed = journal.commit(batch.clone()).is_err();
            disk.arm(None);
            if !failed {
                steps = fails_at;
                break;
            }
            // A redb journal that failed refuses until it is opened again.
            let stored = disk.now.bytes().clone();
            let again = RedbJournal::open_backend(Noted::of(stored), Options::default())
                .unwrap_or_else(|error| panic!("step {fails_at}: {error}"));
            let mut journal = if reopens {
                drop(journal);
                let mut journal = Ordered::new(again);
                journal
                    .start()
                    .unwrap_or_else(|error| panic!("step {fails_at}: {error}"));
                journal
            } else {
                journal.reopened(again);
                journal
            };
            let held = journal
                .end()
                .unwrap_or_else(|error| panic!("step {fails_at}: {error}"))
                .map_or(0, Position::get);
            if !reopens {
                // The handle reads the disk at its next call.
                assert_eq!(held, count(before.len()), "step {fails_at}");
            }
            assert_eq!(
                journal
                    .stage(&batch)
                    .unwrap_or_else(|error| panic!("step {fails_at}: {error}")),
                told,
                "step {fails_at}"
            );
            journal
                .commit(batch.clone())
                .unwrap_or_else(|error| panic!("step {fails_at}: {error}"));
            let mut expected = before;
            expected.extend(batch.iter().map(|record| record.header().id()));
            assert_eq!(order(&journal), expected, "step {fails_at}");
        }
    }
    assert!(steps > 3, "a commit has more than {steps} steps");
    println!("{steps} steps failed, each with and without a new handle");
}
