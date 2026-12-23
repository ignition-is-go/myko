//! A child commits batches in a loop and is killed with SIGKILL at random
//! moments. Every batch it reported as committed must survive whole, no part
//! of an unreported batch may show, and the start count must go up by one.
//!
//! The child reports a batch only after `commit` returns. This proves
//! recovery from a killed process, where the kernel still holds every write
//! the process made. It does not prove recovery from power loss or from a
//! disk that acknowledges a flush it did not do.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use myko_entry::{Delivery, Sequence};
use myko_journal::{Journal, Shelf};
use myko_journal_redb::{Options, RedbJournal};

const CHILD: &str = "MYKO_JOURNAL_KILL_CHILD";
const KILLS: &str = "MYKO_JOURNAL_KILLS";

const fn shelf_of(number: u64) -> Shelf {
    if number.is_multiple_of(7) {
        Shelf::Held
    } else {
        Shelf::Accepted
    }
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

/// The child's loop. It does nothing unless the parent starts it.
#[test]
#[ignore = "run by kill_at_random_moments as a child process"]
fn child_commits_until_killed() {
    let Some(path) = std::env::var_os(CHILD) else {
        return;
    };
    let chain = common::Chain::new(9);
    let mut journal = RedbJournal::open(&path, Options::default())
        .unwrap_or_else(|error| panic!("child open: {error}"));
    let starts = journal.start().unwrap_or_else(|error| panic!("{error}"));
    println!("START {}", starts.0);
    let id = chain.founding.header().chain();
    let (mut previous, mut top) = match journal.top(&id).unwrap_or_else(|e| panic!("{e}")) {
        None => {
            println!("BEGIN 1 1");
            journal
                .commit(vec![common::record(&chain.founding, Shelf::Accepted)])
                .unwrap_or_else(|error| panic!("{error}"));
            println!("DONE 1 1");
            (chain.founding.clone(), 1)
        }
        Some(top) => {
            let records = journal.at(&id, top).unwrap_or_else(|e| panic!("{e}"));
            let [record] = records.as_slice() else {
                panic!("the top holds {} records", records.len());
            };
            let Delivery::Full(entry) = record.delivery() else {
                panic!("the top is withheld");
            };
            (entry.clone(), top.get())
        }
    };
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ u64::from(starts.0));
    loop {
        let size = rng.below(64) + 1;
        let mut batch = Vec::new();
        for offset in 1..=size {
            let entry = chain.after(&previous, top + offset);
            batch.push(common::record(&entry, shelf_of(top + offset)));
            previous = entry;
        }
        println!("BEGIN {} {}", top + 1, top + size);
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
        println!("DONE {} {}", top + 1, top + size);
        top += size;
    }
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

/// Every number from `from` to `to` holds exactly its one entry, whole, on
/// its shelf, and reads the same by id and by place.
fn check_range(journal: &RedbJournal, from: u64, to: u64) {
    let chain = common::Chain::new(9).founding.header().chain();
    for at in from..=to {
        let records = journal
            .at(&chain, number(at))
            .unwrap_or_else(|error| panic!("{error}"));
        let [record] = records.as_slice() else {
            panic!("number {at} holds {} records", records.len());
        };
        assert!(
            matches!(record.delivery(), Delivery::Full(_)),
            "number {at} is not whole"
        );
        assert_eq!(
            record.shelf,
            shelf_of(at),
            "number {at} is on the wrong shelf"
        );
        let by_id = journal
            .entry(&record.header().id())
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            by_id.as_ref(),
            Some(record),
            "number {at} reads differently by id"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn kill_at_random_moments() {
    let kills: u32 = std::env::var(KILLS)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let exe = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
    let chain = common::Chain::new(9).founding.header().chain();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut durable_starts = 0_u32;
    let mut committed = 0_u64;
    let mut checked = 0_u64;
    let mut killed_before_start = 0_u32;
    let mut rolled_back = 0_u32;
    let mut whole_unreported = 0_u32;

    for kill in 0..kills {
        let mut child = Command::new(&exe)
            .args([
                "--exact",
                "child_commits_until_killed",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, &path)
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
        // One kill in eight lands while the child may still be opening.
        let mut early = Vec::new();
        if rng.below(8) != 0 {
            while let Ok(line) = lines.recv_timeout(Duration::from_secs(30)) {
                let started = line.starts_with("START");
                early.push(line);
                if started {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(rng.below(600)));
        child.kill().unwrap_or_else(|error| panic!("{error}"));
        child.wait().unwrap_or_else(|error| panic!("{error}"));
        reader
            .join()
            .unwrap_or_else(|_| panic!("the reader panicked"));
        let seen = read_child(early, &lines);

        let mut journal = RedbJournal::open(&path, Options::default())
            .unwrap_or_else(|error| panic!("reopen after kill {kill}: {error}"));
        let starts = journal.start().unwrap_or_else(|error| panic!("{error}")).0;
        if let Some(child) = seen.starts {
            assert_eq!(starts, child + 1, "kill {kill}: start count");
        } else {
            killed_before_start += 1;
            assert!(
                starts == durable_starts + 1 || starts == durable_starts + 2,
                "kill {kill}: start count {starts} after {durable_starts}"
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
            "kill {kill}: top {top} lost committed {committed}"
        );
        if top > committed {
            let (from, to) = seen
                .begun
                .unwrap_or_else(|| panic!("kill {kill}: top {top} past an unbegun batch"));
            assert!(
                from == committed + 1 && to == top,
                "kill {kill}: a partial batch shows, top {top}, batch {from}..={to}"
            );
            whole_unreported += 1;
            committed = top;
        } else if seen.begun.is_some_and(|(_, to)| to > top) {
            rolled_back += 1;
        }
        check_range(&journal, checked.max(1), top);
        checked = top;
        if kill % 25 == 24 || kill + 1 == kills {
            check_range(&journal, 1, top);
            let held = journal
                .set_aside()
                .unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(
                u64::try_from(held.len()).ok(),
                Some(top / 7),
                "set-aside count"
            );
            assert_eq!(journal.forks(), Ok(Vec::new()));
            let chains = if top == 0 { vec![] } else { vec![chain] };
            assert_eq!(journal.chains(), Ok(chains));
        }
        drop(journal);
    }
    println!(
        "kills {kills}, entries {committed}, starts {durable_starts}, killed before its start \
         was reported {killed_before_start}, killed inside a commit and rolled back \
         {rolled_back}, killed after a commit and before its report {whole_unreported}"
    );
}
