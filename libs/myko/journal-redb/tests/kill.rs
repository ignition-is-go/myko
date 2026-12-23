//! A child commits batches in a loop and is killed with SIGKILL at random
//! moments, most of them inside a commit. Every batch it reported as
//! committed must survive whole, byte for byte, and no part of an unreported
//! batch may show in any index. A second test kills a child while it makes a
//! new journal, and every file left at the journal's path must open.
//!
//! The child reports a batch only after `commit` returns. This proves
//! recovery from a killed process, where the kernel still holds every write
//! the process made. It does not prove recovery from power loss or from a
//! disk that acknowledges a flush it did not do.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread::JoinHandle,
    time::Duration,
};

use myko_entry::{Entry, Sequence};
use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal};

const CHILD: &str = "MYKO_JOURNAL_KILL_CHILD";
const KILLS: &str = "MYKO_JOURNAL_KILLS";
const CREATE_KILLS: &str = "MYKO_JOURNAL_CREATE_KILLS";
/// Added to a number to salt the fork entry at that number.
const FORK_SALT: u64 = 1 << 40;
/// The most entries in one batch, so the parent knows how far past the top
/// an unreported batch can reach.
const MOST: u64 = 64;

const fn shelf_of(number: u64) -> Shelf {
    if number.is_multiple_of(7) {
        Shelf::Held
    } else {
        Shelf::Accepted
    }
}

const fn forked(number: u64) -> bool {
    number.is_multiple_of(11)
}

/// A small generator with a fixed seed, so a failing run repeats.
struct Rng(u64);

impl Rng {
    const fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

fn number(value: u64) -> Sequence {
    Sequence::new(value).unwrap_or_else(|| panic!("number zero"))
}

/// Every entry the child can write, made the same way by child and parent:
/// the entry at number `n` is salted with `n`, and the fork at `n` with
/// `n + FORK_SALT`.
struct Expected {
    chain: common::Chain,
    main: Vec<Entry>,
    forks: BTreeMap<u64, Entry>,
}

impl Expected {
    fn new() -> Self {
        let chain = common::Chain::new(9);
        Self {
            main: vec![chain.founding.clone()],
            chain,
            forks: BTreeMap::new(),
        }
    }

    fn reach(&mut self, to: u64) {
        while u64::try_from(self.main.len()).unwrap_or(u64::MAX) < to {
            let at = u64::try_from(self.main.len()).unwrap_or(u64::MAX) + 1;
            let previous = &self.main[self.main.len() - 1];
            if forked(at) {
                let fork = self.chain.after(previous, at + FORK_SALT);
                self.forks.insert(at, fork);
            }
            let next = self.chain.after(previous, at);
            self.main.push(next);
        }
    }

    fn entry(&mut self, at: u64) -> Entry {
        self.reach(at);
        self.main[usize::try_from(at - 1).unwrap_or(usize::MAX)].clone()
    }

    /// The records at number `at`, ordered by entry id.
    fn records(&mut self, at: u64) -> Vec<Record> {
        self.reach(at);
        let main = self.entry(at);
        let mut records = vec![self.chain.record(&main, shelf_of(at))];
        if let Some(fork) = self.forks.get(&at) {
            records.push(self.chain.record(fork, Shelf::Quarantined));
        }
        records.sort_by_key(|record| record.header().id());
        records
    }
}

/// The child's loop. It does nothing unless the parent starts it.
#[test]
#[ignore = "run by kill_at_random_moments as a child process"]
fn child_commits_until_killed() {
    let Some(path) = std::env::var_os(CHILD) else {
        return;
    };
    let mut expected = Expected::new();
    let mut journal = RedbJournal::open(&path, Options::default())
        .unwrap_or_else(|error| panic!("child open: {error}"));
    let starts = journal.start().unwrap_or_else(|error| panic!("{error}"));
    println!("START {}", starts.0);
    let id = expected.chain.founding.header().chain();
    let stored = journal.top(&id).unwrap_or_else(|e| panic!("{e}"));
    let mut top = stored.map_or_else(
        || {
            println!("BEGIN 1 1");
            journal
                .commit(expected.records(1))
                .unwrap_or_else(|error| panic!("{error}"));
            println!("DONE 1 1");
            1
        },
        Sequence::get,
    );
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ u64::from(starts.0));
    loop {
        let size = rng.below(MOST) + 1;
        let batch: Vec<Record> = (top + 1..=top + size)
            .flat_map(|at| expected.records(at))
            .collect();
        println!("BEGIN {} {}", top + 1, top + size);
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
        println!("DONE {} {}", top + 1, top + size);
        top += size;
    }
}

/// A child that makes a journal and then waits to be killed.
#[test]
#[ignore = "run by kill_during_creation as a child process"]
fn child_creates_until_killed() {
    let Some(path) = std::env::var_os(CHILD) else {
        return;
    };
    println!("READY");
    let journal = RedbJournal::open(&path, Options::default())
        .unwrap_or_else(|error| panic!("child open: {error}"));
    println!("OPENED");
    std::thread::sleep(Duration::from_secs(60));
    drop(journal);
}

fn spawn(test: &str, path: &Path) -> (Child, mpsc::Receiver<String>, JoinHandle<()>) {
    let exe = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
    let mut child = Command::new(exe)
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env(CHILD, path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|error| panic!("{error}"));
    let stdout = child.stdout.take().unwrap_or_else(|| panic!("no stdout"));
    let (send, lines) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    (child, lines, reader)
}

/// Kills the child with SIGKILL and requires that the signal killed it.
fn kill(mut child: Child, reader: JoinHandle<()>, what: &str) {
    child.kill().unwrap_or_else(|error| panic!("{error}"));
    let status = child.wait().unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        status.signal(),
        Some(9),
        "{what}: the child was not killed by SIGKILL: {status}"
    );
    reader
        .join()
        .unwrap_or_else(|_| panic!("the reader panicked"));
}

/// Reads lines until one starts with `word`, keeping every line read.
fn wait_for(lines: &mpsc::Receiver<String>, word: &str, kept: &mut Vec<String>) -> bool {
    while let Ok(line) = lines.recv_timeout(Duration::from_secs(60)) {
        let found = line.starts_with(word);
        kept.push(line);
        if found {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct Seen {
    starts: Option<u32>,
    begun: Option<(u64, u64)>,
    done: Option<u64>,
}

fn read_child(early: Vec<String>, lines: &mpsc::Receiver<String>) -> Seen {
    let mut seen = Seen::default();
    for line in early.into_iter().chain(lines.try_iter()) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let parse = |at: usize| -> u64 {
            words
                .get(at)
                .and_then(|word| word.parse().ok())
                .unwrap_or_else(|| panic!("a child line: {line}"))
        };
        match words.first() {
            Some(&"START") => {
                seen.starts = Some(u32::try_from(parse(1)).unwrap_or_else(|e| panic!("{e}")));
            }
            Some(&"BEGIN") => seen.begun = Some((parse(1), parse(2))),
            Some(&"DONE") => seen.done = Some(parse(2)),
            _ => {}
        }
    }
    seen
}

/// Every number from `from` to `to` holds exactly the expected records, byte
/// for byte, by place and by id.
fn check_range(journal: &RedbJournal, expected: &mut Expected, from: u64, to: u64, kill: u32) {
    let chain = expected.chain.founding.header().chain();
    for at in from..=to {
        let want = expected.records(at);
        let found = journal
            .at(&chain, number(at))
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(
            found == want,
            "kill {kill}: number {at} holds other records"
        );
        for record in &want {
            let by_id = journal
                .entry(&record.header().id())
                .unwrap_or_else(|error| panic!("{error}"));
            assert!(
                by_id.as_ref() == Some(record),
                "kill {kill}: number {at} reads differently by id"
            );
        }
    }
}

/// Nothing past `top` shows by place or by id: no part of a batch the child
/// did not finish.
fn check_nothing_past(journal: &RedbJournal, expected: &mut Expected, top: u64, kill: u32) {
    let chain = expected.chain.founding.header().chain();
    for at in top + 1..=top + MOST {
        assert_eq!(
            journal.at(&chain, number(at)).map(|found| found.len()),
            Ok(0),
            "kill {kill}: number {at} past the top {top} holds records"
        );
        for record in expected.records(at) {
            assert_eq!(
                journal.entry(&record.header().id()),
                Ok(None),
                "kill {kill}: an entry at {at} past the top {top} is stored"
            );
        }
    }
}

/// The whole-journal indexes match the expected entries up to `top`.
fn check_indexes(journal: &RedbJournal, expected: &mut Expected, top: u64, kill: u32) {
    let chain = expected.chain.founding.header().chain();
    let forks: Vec<_> = (1..=top)
        .filter(|&at| forked(at))
        .map(|at| (chain, number(at)))
        .collect();
    assert!(
        journal.forks() == Ok(forks),
        "kill {kill}: the fork index differs"
    );
    let mut aside: Vec<Record> = (1..=top)
        .flat_map(|at| expected.records(at))
        .filter(|record| record.shelf != Shelf::Accepted)
        .collect();
    aside.sort_by_key(|record| record.header().id());
    assert!(
        journal.set_aside() == Ok(aside),
        "kill {kill}: the set-aside index differs"
    );
    let chains = if top == 0 { vec![] } else { vec![chain] };
    assert_eq!(journal.chains(), Ok(chains), "kill {kill}: chains");
    let found = journal
        .top(&chain)
        .unwrap_or_else(|error| panic!("{error}"))
        .map_or(0, Sequence::get);
    assert_eq!(found, top, "kill {kill}: top");
}

fn count(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
#[allow(clippy::too_many_lines)]
fn kill_at_random_moments() {
    let kills = count(KILLS, 20);
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let mut expected = Expected::new();
    let chain = expected.chain.founding.header().chain();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut durable_starts = 0_u32;
    let mut committed = 0_u64;
    let mut checked = 0_u64;
    let mut killed_before_start = 0_u32;
    let mut rolled_back = 0_u32;
    let mut whole_unreported = 0_u32;
    let mut between = 0_u32;

    for kill_at in 0..kills {
        let (child, lines, reader) = spawn("child_commits_until_killed", &path);
        // One kill in eight lands while the child may still be opening. The
        // rest land a little after a batch begins, so most land inside a
        // commit.
        let mut early = Vec::new();
        if rng.below(8) == 0 {
            std::thread::sleep(Duration::from_micros(rng.below(200_000)));
        } else {
            let mut begun = 0;
            let wanted = rng.below(4) + 1;
            while begun < wanted && wait_for(&lines, "BEGIN", &mut early) {
                begun += 1;
            }
            std::thread::sleep(Duration::from_micros(rng.below(3_000)));
        }
        kill(child, reader, &format!("kill {kill_at}"));
        let seen = read_child(early, &lines);

        let mut journal = RedbJournal::open(&path, Options::default())
            .unwrap_or_else(|error| panic!("reopen after kill {kill_at}: {error}"));
        let starts = journal.start().unwrap_or_else(|error| panic!("{error}")).0;
        if let Some(child) = seen.starts {
            assert_eq!(starts, child + 1, "kill {kill_at}: start count");
        } else {
            killed_before_start += 1;
            assert!(
                starts == durable_starts + 1 || starts == durable_starts + 2,
                "kill {kill_at}: start count {starts} after {durable_starts}"
            );
        }
        durable_starts = starts;
        if let Some(done) = seen.done {
            committed = done;
        }
        let top = journal
            .top(&chain)
            .unwrap_or_else(|error| panic!("{error}"))
            .map_or(0, Sequence::get);
        assert!(
            top >= committed,
            "kill {kill_at}: top {top} lost committed {committed}"
        );
        let open_batch = seen.begun.filter(|&(_, to)| to > committed);
        if top > committed {
            let (from, to) = open_batch
                .unwrap_or_else(|| panic!("kill {kill_at}: top {top} past an unbegun batch"));
            assert!(
                from == committed + 1 && to == top,
                "kill {kill_at}: a partial batch shows, top {top}, batch {from}..={to}"
            );
            whole_unreported += 1;
            committed = top;
        } else if open_batch.is_some() {
            rolled_back += 1;
        } else {
            between += 1;
        }
        check_range(&journal, &mut expected, checked.max(1), top, kill_at);
        check_nothing_past(&journal, &mut expected, top, kill_at);
        check_indexes(&journal, &mut expected, top, kill_at);
        checked = top;
        if kill_at % 25 == 24 || kill_at + 1 == kills {
            check_range(&journal, &mut expected, 1, top, kill_at);
        }
        drop(journal);
    }
    println!(
        "kills {kills}, entries {committed}, starts {durable_starts}, killed before its start \
         was reported {killed_before_start}, killed inside a commit and rolled back \
         {rolled_back}, killed after a commit and before its report {whole_unreported}, killed \
         between commits {between}"
    );
}

#[test]
fn kill_during_creation() {
    let kills = count(CREATE_KILLS, 20);
    let dir = common::scratch();
    let mut rng = Rng(0x5851_f42d_4c95_7f2d);
    let (mut absent, mut made, mut leftovers) = (0_u32, 0_u32, 0_u32);
    for kill_at in 0..kills {
        let path = dir.path().join(format!("journal-{kill_at}.redb"));
        let creating = dir.path().join(format!(".journal-{kill_at}.redb.creating"));
        let (child, lines, reader) = spawn("child_creates_until_killed", &path);
        let mut early = Vec::new();
        assert!(
            wait_for(&lines, "READY", &mut early),
            "the child never started"
        );
        std::thread::sleep(Duration::from_micros(rng.below(6_000)));
        kill(child, reader, &format!("creation kill {kill_at}"));
        if path.exists() {
            made += 1;
        } else {
            absent += 1;
        }
        if creating.exists() {
            leftovers += 1;
        }
        let mut journal = RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| {
            panic!("creation kill {kill_at}: the journal does not open: {error}")
        });
        assert!(
            journal.start().is_ok(),
            "creation kill {kill_at}: the journal does not take a start"
        );
        assert!(
            !creating.exists(),
            "creation kill {kill_at}: the leftover stayed"
        );
        drop(journal);
        std::fs::remove_file(&path).ok();
    }
    println!(
        "creation kills {kills}, unopenable 0, journal at its path {made}, no journal yet \
         {absent}, temporary file left behind {leftovers}"
    );
}
