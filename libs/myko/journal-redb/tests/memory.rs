//! A journal far larger than its page cache opens, and answers every read, in
//! memory that does not grow with the file.
//!
//! The suite opens a journal of about 100 MB in a child that may not allocate
//! 64 MB. Two more tests run by hand, in release, on a journal of
//! `MYKO_JOURNAL_OPEN_ENTRIES` entries (600,000 make about 1.1 GB). One opens
//! it in a control group with 128 MB, which counts the kernel's cached pages
//! too. The other measures reads and commits at several cache sizes:
//!
//! `cargo test --release -p myko-journal-redb --test memory -- --ignored --nocapture --test-threads 1 by_hand`

#![cfg(target_os = "linux")]
// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::exit
)]

mod common;

use std::{
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use myko_entry::{Delivery, Sequence};
use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{CACHE_ENV, LAYOUT, OpenError, Options, RedbJournal};

const FILE: &str = "MYKO_JOURNAL_MEMORY_FILE";
const ENTRIES: &str = "MYKO_JOURNAL_OPEN_ENTRIES";
/// How long a child may live, whatever its parent does.
const LIFE: Duration = Duration::from_mins(10);
const CHAINS: u8 = 8;

fn opened(path: &Path) -> RedbJournal {
    RedbJournal::open(path, Options::default()).unwrap_or_else(|error| panic!("{error}"))
}

fn commit(journal: &mut RedbJournal, batch: Vec<Record>) {
    journal
        .commit(batch)
        .unwrap_or_else(|error| panic!("{error}"));
}

/// Fills a journal with `entries` entries over [`CHAINS`] chains, each entry
/// with a field of `size` bytes, or none.
fn fill(path: &Path, entries: u64, size: Option<usize>, per_commit: u64) {
    let mut chains: Vec<_> = (0..CHAINS)
        .map(|seed| {
            let chain = common::Chain::new(50 + seed);
            let last = chain.founding.clone();
            (chain, last)
        })
        .collect();
    let mut journal = opened(path);
    commit(
        &mut journal,
        chains
            .iter()
            .map(|(chain, first)| chain.record(first, Shelf::Accepted))
            .collect(),
    );
    let mut made = u64::from(CHAINS);
    while made < entries {
        for (chain, last) in &mut chains {
            let mut batch = Vec::new();
            for _ in 0..per_commit {
                *last = size.map_or_else(
                    || chain.after(last, made),
                    |size| chain.sized_after(last, made, size),
                );
                made += 1;
                batch.push(chain.record(last, Shelf::Accepted));
            }
            commit(&mut journal, batch);
        }
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

/// Runs `child` of this file on `path` behind `before`, and waits for it.
fn run(before: &[&str], child: &str, path: &Path, cache: Option<usize>) -> ExitStatus {
    let exe = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
    let (program, args) = before
        .split_first()
        .unwrap_or_else(|| panic!("nothing to run the child with"));
    let mut command = Command::new(program);
    command
        .args(args)
        .arg(exe)
        .args(["--exact", child, "--ignored", "--nocapture"])
        .env(FILE, path)
        .env_remove(CACHE_ENV);
    if let Some(bytes) = cache {
        command.env(CACHE_ENV, bytes.to_string());
    }
    if cache.is_some_and(|bytes| bytes == LARGE) {
        // It is meant to run out of memory, and says so at length.
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut running = Running(command.spawn().unwrap_or_else(|error| panic!("{error}")));
    let end = Instant::now() + LIFE;
    while Instant::now() < end {
        if let Some(status) = running.0.try_wait().unwrap_or_else(|e| panic!("{e}")) {
            return status;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{child} did not finish in {LIFE:?}");
}

/// redb's own default.
const LARGE: usize = 1 << 30;

fn file() -> Option<std::path::PathBuf> {
    let path = std::env::var_os(FILE)?;
    std::thread::spawn(|| {
        std::thread::sleep(LIFE);
        std::process::exit(3);
    });
    Some(path.into())
}

/// The most memory this process has held, in MB.
fn peak() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|text| text.trim().trim_end_matches(" kB").trim().parse().ok())
        .map_or(0, |kilobytes: u64| kilobytes / 1024)
}

/// Every number on every chain, in order.
fn places(journal: &RedbJournal) -> Vec<(myko_entry::ChainId, Sequence)> {
    let chains = journal.chains().unwrap_or_else(|error| panic!("{error}"));
    chains
        .into_iter()
        .flat_map(|chain| {
            let top = journal
                .top(&chain)
                .unwrap_or_else(|error| panic!("{error}"))
                .map_or(0, Sequence::get);
            (1..=top).filter_map(move |number| Some((chain, Sequence::new(number)?)))
        })
        .collect()
}

fn read(journal: &RedbJournal, place: &(myko_entry::ChainId, Sequence)) -> Vec<Record> {
    let found = journal
        .at(&place.0, place.1)
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(!found.is_empty(), "a number is missing");
    found
}

#[test]
#[ignore = "run by the tests here as a child process"]
fn child_opens_and_reads() {
    let Some(path) = file() else { return };
    let started = Instant::now();
    let journal = opened(&path);
    let seconds = started.elapsed().as_secs_f64();
    let after_open = peak();
    let places = places(&journal);
    for place in &places {
        read(&journal, place);
    }
    println!(
        "opened in {seconds:.2} s with a peak of {after_open} MB, then read all {} entries with \
         a peak of {} MB",
        places.len(),
        peak()
    );
}

#[test]
#[ignore = "run by the tests here as a child process"]
fn child_is_refused_the_layout() {
    let Some(path) = file() else { return };
    let refused = RedbJournal::open(&path, Options::default());
    assert!(
        matches!(
            refused,
            Err(OpenError::UnknownLayout {
                found: UNKNOWN_LAYOUT
            })
        ),
        "{refused:?}"
    );
}

#[test]
#[ignore = "run by the tests here as a child process"]
fn child_opens_with_its_own_cache_size() {
    let Some(path) = file() else { return };
    let set = std::env::var(CACHE_ENV);
    assert_eq!(set.as_deref(), Ok("not a number"));
    let refused = RedbJournal::open(&path, Options::default());
    assert!(
        matches!(refused, Err(OpenError::BadCacheSetting)),
        "{refused:?}"
    );
    let options = Options {
        cache_size: Some(1 << 20),
    };
    RedbJournal::open(&path, options).unwrap_or_else(|error| panic!("{error}"));
}

/// The environment is read only when the caller sets no cache size.
#[test]
fn the_option_comes_before_the_environment() {
    let dir = common::scratch();
    let path = dir.path().join("small.redb");
    drop(opened(&path));
    let setting = format!("{CACHE_ENV}=not a number");
    let status = run(
        &["env", &setting],
        "child_opens_with_its_own_cache_size",
        &path,
        None,
    );
    assert!(status.success(), "{status}");
}

/// With nothing set, a journal larger than the default cache is read whole in
/// memory that redb's own default overruns.
#[test]
fn the_default_cache_is_bounded() {
    let dir = common::scratch();
    let path = dir.path().join("large.redb");
    fill(&path, 200, Some(1 << 20), 1);
    let limited = [
        "sh",
        "-c",
        "ulimit -c 0; ulimit -d 131072; exec \"$0\" \"$@\"",
    ];
    let status = run(&limited, "child_opens_and_reads", &path, None);
    assert!(status.success(), "{status}");
    let status = run(&limited, "child_opens_and_reads", &path, Some(LARGE));
    assert!(!status.success(), "a cache of 1 GiB fits in 128 MB");
}

const UNKNOWN_LAYOUT: u32 = LAYOUT + 1;

fn name_an_unknown_layout(path: &Path) -> Result<(), redb::Error> {
    let txn = redb::Database::create(path)?.begin_write()?;
    txn.open_table(redb::TableDefinition::<&str, &[u8]>::new("meta"))?
        .insert("layout", UNKNOWN_LAYOUT.to_be_bytes().as_slice())?;
    txn.commit()?;
    Ok(())
}

/// The child may allocate 64 MB, and its cache is 16 MB. The same child with
/// redb's own default cache runs out, so the limit does count.
#[test]
fn a_journal_larger_than_the_memory_limit_opens() {
    let dir = common::scratch();
    let path = dir.path().join("large.redb");
    fill(&path, 100, Some(1 << 20), 1);
    let size = std::fs::metadata(&path).map_or(0, |meta| meta.len());
    assert!(size > 96 << 20, "the journal is only {size} bytes");
    let limited = [
        "sh",
        "-c",
        "ulimit -c 0; ulimit -d 65536; exec \"$0\" \"$@\"",
    ];
    let status = run(&limited, "child_opens_and_reads", &path, Some(16 << 20));
    assert!(status.success(), "{status}");
    let status = run(&limited, "child_opens_and_reads", &path, Some(LARGE));
    assert!(!status.success(), "a cache of 1 GiB fits in 64 MB");
    // The check at open reads every page too, but takes a small cache of its
    // own whatever the journal is given. A layout this build does not know is
    // refused once the check is done, so nothing else reads the file here.
    name_an_unknown_layout(&path).unwrap_or_else(|error| panic!("{error}"));
    let status = run(&limited, "child_is_refused_the_layout", &path, Some(LARGE));
    assert!(status.success(), "the check at open: {status}");
}

fn wanted() -> u64 {
    std::env::var(ENTRIES)
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(600_000)
}

#[test]
#[ignore = "by hand, in release; it needs systemd-run"]
fn by_hand_a_gigabyte_opens_under_128_mb() {
    let dir = common::scratch();
    let path = dir.path().join("gigabyte.redb");
    fill(&path, wanted(), None, 250);
    println!(
        "{} bytes",
        std::fs::metadata(&path).map_or(0, |meta| meta.len())
    );
    let limited = [
        "systemd-run",
        "--user",
        "--scope",
        "-q",
        "-p",
        "MemoryMax=128M",
        "-p",
        "MemorySwapMax=0",
    ];
    let status = run(&limited, "child_opens_and_reads", &path, None);
    assert!(status.success(), "{status}");
}

/// A small generator with a fixed seed, so every size reads the same places.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(bound).unwrap_or(u64::MAX)).unwrap_or(0)
    }
}

#[test]
#[ignore = "run by by_hand_rates_by_cache_size as a child process"]
fn child_rates() {
    let Some(path) = file() else { return };
    let rate = |count: u32, started: Instant| f64::from(count) / started.elapsed().as_secs_f64();
    let started = Instant::now();
    let mut journal = opened(&path);
    let open = started.elapsed().as_secs_f64();
    let places = places(&journal);
    let mut rng = Rng(0x51ed_270b_86a7_93d1);
    let mut random = |journal: &RedbJournal, count: u32, among: usize| {
        let started = Instant::now();
        for _ in 0..count {
            let place = places
                .get(rng.below(among))
                .unwrap_or_else(|| panic!("no place"));
            std::hint::black_box(read(journal, place));
        }
        rate(count, started)
    };
    // One pass to fill the cache, and one to measure.
    random(&journal, 300_000, places.len());
    let anywhere = random(&journal, 300_000, places.len());
    random(&journal, 100_000, places.len() / 50);
    let hot = random(&journal, 100_000, places.len() / 50);

    let chain = common::Chain::new(50);
    let id = chain.founding.header().chain();
    let top = journal
        .top(&id)
        .unwrap_or_else(|error| panic!("{error}"))
        .unwrap_or_else(|| panic!("the chain is empty"));
    let Some(Delivery::Full(mut last)) = read(&journal, &(id, top))
        .pop()
        .map(|record| record.delivery().clone())
    else {
        panic!("the top is withheld");
    };
    let mut writes = |journal: &mut RedbJournal, commits: u32, per_commit: u32| {
        let batches: Vec<Vec<Record>> = (0..commits)
            .map(|_| {
                (0..per_commit)
                    .map(|_| {
                        last = chain.after(&last, 1 << 41);
                        chain.record(&last, Shelf::Accepted)
                    })
                    .collect()
            })
            .collect();
        let started = Instant::now();
        for batch in batches {
            commit(journal, batch);
        }
        rate(commits, started)
    };
    let single = writes(&mut journal, 500, 1);
    let batched = writes(&mut journal, 100, 100);
    println!(
        "open {open:.2} s | reads anywhere {anywhere:.0}/s | reads of 2% {hot:.0}/s | commits of \
         1 {single:.0}/s | commits of 100 {batched:.0}/s | peak {} MB",
        peak()
    );
}

#[test]
#[ignore = "a measurement, by hand in release"]
fn by_hand_rates_by_cache_size() {
    let dir = common::scratch();
    let path = dir.path().join("rates.redb");
    fill(&path, wanted(), None, 250);
    println!(
        "{} bytes",
        std::fs::metadata(&path).map_or(0, |meta| meta.len())
    );
    for round in 0..3 {
        for megabytes in [16_usize, 64, 256, 1024] {
            print!("round {round}, cache {megabytes:>4} MiB: ");
            std::io::Write::flush(&mut std::io::stdout()).ok();
            let bytes = Some(megabytes << 20).filter(|&bytes| bytes != LARGE);
            let status = run(&["env"], "child_rates", &path, bytes.or(Some(LARGE - 1)));
            assert!(status.success(), "{status}");
        }
    }
}
