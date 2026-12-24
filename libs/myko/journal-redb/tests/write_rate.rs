//! Measures commits per second for single-entry commits and for batches of
//! 100. Signing happens before the clock starts, so the rate is the
//! journal's alone.
//!
//! `MYKO_JOURNAL_SCRATCH=<folder> cargo test --release -p myko-journal-redb --test write_rate -- --ignored --nocapture`

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::time::Instant;

use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal};

fn chain_of(seed: u8, entries: u64) -> Vec<Record> {
    let chain = common::Chain::new(seed);
    let mut records = vec![chain.record(&chain.founding, Shelf::Accepted)];
    let mut previous = chain.founding.clone();
    for salt in 0..entries {
        let next = chain.after(&previous, salt);
        records.push(chain.record(&next, Shelf::Accepted));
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

/// Measures what the check on every read costs: rebuilding a stored entry
/// with its id and content checked, against decoding it with no check, and
/// a whole `entry` read.
#[test]
#[ignore = "a measurement, run by hand in release"]
fn read_check_cost() {
    use myko_entry::{Unverified, stored};

    let rounds = 20_000_u32;
    let records = chain_of(13, 999);
    let stored_bytes: Vec<_> = records
        .iter()
        .map(|record| (record.header().id(), record.durable().stored_bytes()))
        .collect();
    let per_read = |seconds: f64, reads: usize| {
        #[allow(clippy::cast_precision_loss, clippy::as_conversions)]
        let reads = reads as f64;
        seconds * 1e9 / reads
    };
    let reads = stored_bytes.len() * usize::try_from(rounds / 1000).unwrap_or(1);

    let started = Instant::now();
    for _ in 0..rounds / 1000 {
        for (_, bytes) in &stored_bytes {
            std::hint::black_box(Unverified::decode(bytes).unwrap_or_else(|e| panic!("{e}")));
        }
    }
    let decode = per_read(started.elapsed().as_secs_f64(), reads);

    let started = Instant::now();
    for _ in 0..rounds / 1000 {
        for (id, bytes) in &stored_bytes {
            std::hint::black_box(
                stored::read_own_committed(id, bytes).unwrap_or_else(|e| panic!("{e}")),
            );
        }
    }
    let checked = per_read(started.elapsed().as_secs_f64(), reads);

    let dir = common::scratch();
    let mut journal = RedbJournal::open(dir.path().join("read.redb"), Options::default())
        .unwrap_or_else(|error| panic!("{error}"));
    journal
        .commit(records)
        .unwrap_or_else(|error| panic!("{error}"));
    let started = Instant::now();
    for _ in 0..rounds / 1000 {
        for (id, _) in &stored_bytes {
            std::hint::black_box(journal.entry(id).unwrap_or_else(|e| panic!("{e}")));
        }
    }
    let whole = per_read(started.elapsed().as_secs_f64(), reads);
    println!(
        "{reads} reads, {} stored bytes each on average: decode only {decode:.0} ns, \
         read_own_committed {checked:.0} ns, journal entry() {whole:.0} ns",
        stored_bytes
            .iter()
            .map(|(_, bytes)| bytes.len())
            .sum::<usize>()
            / stored_bytes.len()
    );
}

/// Measures how long `open` takes on a finished journal of
/// `MYKO_JOURNAL_OPEN_ENTRIES` entries, first with its pages dropped from the
/// kernel's cache (Linux, through `dd`), and then with them in it.
#[test]
#[ignore = "a measurement, run by hand in release"]
fn open_cost() {
    let wanted: u64 = std::env::var("MYKO_JOURNAL_OPEN_ENTRIES")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(18_000);
    let dir = common::scratch();
    let path = dir.path().join("open.redb");
    let size = || std::fs::metadata(&path).map_or(0, |meta| meta.len());
    let mut chains: Vec<_> = (0..8)
        .map(|seed| {
            let chain = common::Chain::new(50 + seed);
            let last = chain.founding.clone();
            (chain, last)
        })
        .collect();
    let mut journal =
        RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
    journal
        .commit(
            chains
                .iter()
                .map(|(chain, first)| chain.record(first, Shelf::Accepted))
                .collect(),
        )
        .unwrap_or_else(|error| panic!("{error}"));
    let mut entries = 8_u64;
    while entries < wanted {
        let mut batch = Vec::new();
        for (chain, last) in &mut chains {
            for _ in 0..250 {
                *last = chain.after(last, entries);
                entries += 1;
                batch.push(chain.record(last, Shelf::Accepted));
            }
        }
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
    }
    drop(journal);
    for round in 0..6 {
        let cold = round % 2 == 0;
        if cold {
            let dropped = std::process::Command::new("dd")
                .arg(format!("if={}", path.display()))
                .args(["iflag=nocache", "count=0"])
                .stderr(std::process::Stdio::null())
                .status();
            assert!(dropped.is_ok_and(|status| status.success()), "no dd");
        }
        let started = Instant::now();
        let journal =
            RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
        let seconds = started.elapsed().as_secs_f64();
        println!(
            "{} bytes, {entries} entries, {}: open {seconds:.3} s",
            size(),
            if cold { "cold" } else { "warm" }
        );
        drop(journal);
    }
    for _ in 0..3 {
        // As a kill inside a commit leaves it: the file names the older one.
        let mut bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("{error}"));
        bytes[9] ^= 1;
        std::fs::write(&path, bytes).unwrap_or_else(|error| panic!("{error}"));
        std::fs::File::open(&path)
            .and_then(|file| file.sync_all())
            .unwrap_or_else(|error| panic!("{error}"));
        let started = Instant::now();
        let journal =
            RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| panic!("{error}"));
        let seconds = started.elapsed().as_secs_f64();
        println!(
            "{} bytes, taking the newer commit: open {seconds:.3} s",
            size()
        );
        drop(journal);
    }
}
