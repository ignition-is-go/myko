//! A flush that fails once. Linux then counts the pages it could not write as
//! clean: reads go on giving them from the cache, a later flush reports
//! success without them, and the cache may drop them at any time. What the
//! disk held before then shows again.
//!
//! A commit fails on such a flush, and the next open can find it whole in the
//! cache. If the journal takes it, it must still be there once the cache is
//! gone.
//!
//! The kernel here is simulated.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{
    collections::BTreeSet,
    io::Error,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use myko_entry::Sequence;
use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{OpenError, Options, RedbJournal, StorageBackend};

const PAGE: usize = 4096;
/// The entries in the batches before the one that fails.
const REPORTED: usize = 8;

/// A small generator with a fixed seed, so a failing run repeats.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    const fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

#[derive(Debug, Clone)]
struct Pages {
    disk: Vec<u8>,
    cache: Vec<u8>,
    dirty: BTreeSet<usize>,
    /// Flushes until one fails.
    fails_in: Option<usize>,
    /// Of four pages in the flush that fails, how many are lost.
    loses: u64,
    rng: Rng,
}

impl Pages {
    fn write_back(&mut self, page: usize) {
        let from = page * PAGE;
        let to = (from + PAGE).min(self.cache.len());
        if from < to {
            self.disk[from..to].copy_from_slice(&self.cache[from..to]);
        }
    }
}

#[derive(Debug, Clone)]
struct Kernel(Arc<Mutex<Pages>>);

impl Kernel {
    fn new(seed: u64, loses: u64) -> Self {
        Self(Arc::new(Mutex::new(Pages {
            disk: Vec::new(),
            cache: Vec::new(),
            dirty: BTreeSet::new(),
            fails_in: None,
            loses,
            rng: Rng(seed),
        })))
    }

    fn pages(&self) -> MutexGuard<'_, Pages> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arm(&self, at: Option<usize>) {
        self.pages().fails_in = at;
    }

    /// Whether the armed failure is still to come.
    fn armed(&self) -> bool {
        self.pages().fails_in.is_some()
    }

    /// The power fails, or the machine restarts: only the disk is left.
    fn drop_cache(&self) {
        let mut pages = self.pages();
        let Pages {
            disk, cache, dirty, ..
        } = &mut *pages;
        cache.clone_from(disk);
        dirty.clear();
        drop(pages);
    }
}

fn index(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

impl StorageBackend for Kernel {
    fn len(&self) -> Result<u64, Error> {
        u64::try_from(self.pages().cache.len()).map_err(Error::other)
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        let at = index(offset);
        out.copy_from_slice(&self.pages().cache[at..at + out.len()]);
        Ok(())
    }
    fn set_len(&self, len: u64) -> Result<(), Error> {
        let mut pages = self.pages();
        pages.cache.resize(index(len), 0);
        pages.disk.resize(index(len), 0);
        drop(pages);
        Ok(())
    }
    fn sync_data(&self) -> Result<(), Error> {
        let mut pages = self.pages();
        let fails = pages.fails_in == Some(0);
        pages.fails_in = pages.fails_in.and_then(|left| left.checked_sub(1));
        for page in std::mem::take(&mut pages.dirty) {
            let loses = pages.loses;
            if !fails || pages.rng.below(4) >= loses {
                pages.write_back(page);
            }
        }
        drop(pages);
        if fails {
            Err(Error::other("the disk failed"))
        } else {
            Ok(())
        }
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        let at = index(offset);
        let mut pages = self.pages();
        pages.cache[at..at + data.len()].copy_from_slice(data);
        pages
            .dirty
            .extend(at / PAGE..(at + data.len()).div_ceil(PAGE));
        drop(pages);
        Ok(())
    }
}

fn opened(kernel: &Kernel) -> Result<RedbJournal, OpenError> {
    RedbJournal::open_backend(kernel.clone(), Options::default())
}

#[derive(Debug, Default)]
struct Tally {
    runs: u32,
    taken: u32,
    failures: Vec<String>,
}

/// Commits, fails one flush of a second commit or of the close after it, and
/// opens again. With `also`, that flush of the next open fails too, and one
/// more open follows. The top the journal then gives must outlive the cache.
fn run(tally: &mut Tally, records: &[Record], seed: u64, loses: u64, also: Option<usize>) {
    let id = records[0].header().chain();
    let top = |journal: &RedbJournal| {
        journal
            .top(&id)
            .unwrap_or_else(|error| panic!("{error}"))
            .map_or(0, Sequence::get)
    };
    for flush in 0.. {
        let kernel = Kernel::new(seed, loses);
        let mut journal = opened(&kernel).unwrap_or_else(|error| panic!("{error}"));
        for batch in [&records[..1], &records[1..REPORTED]] {
            journal
                .commit(batch.to_vec())
                .unwrap_or_else(|error| panic!("{error}"));
        }
        kernel.arm(Some(flush));
        let result = journal.commit(records[REPORTED..].to_vec());
        let (before, all) = (number(REPORTED), number(records.len()));
        let reported = if result.is_ok() { all } else { before };
        drop(journal);
        if kernel.armed() {
            break;
        }
        kernel.arm(also);
        let mut told = match opened(&kernel) {
            Ok(journal) => top(&journal),
            Err(error) => {
                assert!(also.is_some(), "flush {flush}: {error}");
                0
            }
        };
        kernel.arm(None);
        tally.runs += 1;
        // Each of these after the first finds only what the disk holds.
        for open in 0..3 {
            match opened(&kernel) {
                Ok(journal) => {
                    let now = top(&journal);
                    if now < reported.max(told) || (now != before && now != all) {
                        tally.failures.push(format!(
                            "flush {flush}, {loses} of 4 lost, open {open}: top {now} after \
                             {told}, and {reported} was reported"
                        ));
                    }
                    told = now;
                }
                Err(error) => {
                    tally.failures.push(format!(
                        "flush {flush}, {loses} of 4 lost, open {open}: {error}"
                    ));
                    break;
                }
            }
            kernel.drop_cache();
        }
        tally.taken += u32::from(told > reported);
    }
}

fn number(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

#[test]
fn a_commit_taken_after_a_failed_flush_outlives_the_cache() {
    let chain = common::Chain::new(21);
    let mut last = chain.founding.clone();
    let mut records = vec![chain.record(&last, Shelf::Accepted)];
    for salt in 1..24 {
        last = chain.after(&last, salt);
        records.push(chain.record(&last, Shelf::Accepted));
    }
    let mut tally = Tally::default();
    for also in [None, Some(0), Some(1), Some(2), Some(3)] {
        for (loses, seeds) in [(1, 3), (3, 3), (4, 1)] {
            for seed in 1..=seeds {
                run(&mut tally, &records, seed * 0x9e37_79b9, loses, also);
            }
        }
    }
    println!(
        "{} runs, {} took a commit that had failed, {} went wrong",
        tally.runs,
        tally.taken,
        tally.failures.len()
    );
    assert!(tally.taken > 0, "no failed commit was taken");
    assert!(
        tally.failures.is_empty(),
        "{} of {} went wrong, the first: {}",
        tally.failures.len(),
        tally.runs,
        tally.failures[0]
    );
}
