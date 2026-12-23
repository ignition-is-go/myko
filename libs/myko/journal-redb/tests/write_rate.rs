//! Measures commits per second for single-entry commits and for batches of
//! 100. Signing happens before the clock starts, so the rate is the
//! journal's alone.
//!
//! `MYKO_JOURNAL_SCRATCH=<folder> cargo test --release -p myko-journal-redb --test write_rate -- --ignored --nocapture`

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects
)]

mod common;

use std::time::Instant;

use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal};

fn chain_of(seed: u8, entries: u64) -> Vec<Record> {
    let chain = common::Chain::new(seed);
    let mut records = vec![common::record(&chain.founding, Shelf::Accepted)];
    let mut previous = chain.founding.clone();
    for salt in 0..entries {
        let next = chain.after(&previous, salt);
        records.push(common::record(&next, Shelf::Accepted));
        previous = next;
    }
    records
}

fn run(folder: &std::path::Path, name: &str, seed: u8, commits: u64, per_commit: usize) {
    let path = folder.join(name);
    let mut journal =
        RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
    let total = commits * u64::try_from(per_commit).unwrap_or_else(|e| panic!("{e}"));
    let mut records = chain_of(seed, total).into_iter();
    let first: Vec<_> = records.by_ref().take(1).collect();
    journal
        .commit(first)
        .unwrap_or_else(|error| panic!("{error}"));
    let started = Instant::now();
    for _ in 0..commits {
        let batch: Vec<_> = records.by_ref().take(per_commit).collect();
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
    }
    let seconds = started.elapsed().as_secs_f64();
    #[allow(clippy::cast_precision_loss, clippy::as_conversions)]
    let (commits_f, total_f) = (commits as f64, total as f64);
    println!(
        "{per_commit:>4} per commit: {commits} commits in {seconds:.2} s, {:.0} commits/s, \
         {:.0} entries/s",
        commits_f / seconds,
        total_f / seconds
    );
    drop(journal);
    std::fs::remove_file(&path).ok();
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn write_rate() {
    let commits = std::env::var("MYKO_JOURNAL_COMMITS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(500);
    let dir = common::scratch();
    run(dir.path(), "single.redb", 11, commits, 1);
    run(dir.path(), "batch.redb", 12, commits, 100);
}
