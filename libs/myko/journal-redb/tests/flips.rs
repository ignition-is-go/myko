//! Flips one bit at a time in a finished journal and requires that no flip
//! lets a node use a number twice, and that none ends the process.
//!
//! Every flip runs in memory, in a child process, because a panic inside a
//! drop aborts and no test can catch that. The child reports what each flip
//! did, and the parent goes on after a flip that killed the child.
//!
//! A small sample runs by default. For the whole set:
//!
//! `MYKO_JOURNAL_FLIP_EVERY=1 MYKO_JOURNAL_RANDOM_FLIPS=3000 cargo test --release -p myko-journal-redb --test flips -- --nocapture`

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::exit,
    clippy::indexing_slicing
)]

mod common;

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use myko_entry::{ChainId, EntryId, Sequence};
use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{OpenError, Options, RedbJournal};

const FILE: &str = "MYKO_JOURNAL_FLIP_FILE";
const LIST: &str = "MYKO_JOURNAL_FLIP_LIST";
const FROM: &str = "MYKO_JOURNAL_FLIP_FROM";
const EVERY: &str = "MYKO_JOURNAL_FLIP_EVERY";
const RANDOM: &str = "MYKO_JOURNAL_RANDOM_FLIPS";
const MARK: &str = "\u{1e}journal-flip:";
/// How long one flip may take before the parent ends the child.
const PATIENCE: Duration = Duration::from_secs(60);
/// How long a child may live, whatever its parent does.
const LIFE: Duration = Duration::from_mins(30);
/// The part of a redb file that no page checksum covers.
const HEADER: usize = 320;
/// The byte that holds redb's flags, one of which picks the commit to open.
const GOD_BYTE: usize = 9;
const PAGE: usize = 4096;
/// Entries on the long chain when the file is done.
const LONG: u64 = 301;

/// What the journal under test holds, made the same way by parent and child.
struct Content {
    long: common::Chain,
    short: common::Chain,
    batches: Vec<Vec<Record>>,
    /// What a node would write next, enough to make the file grow.
    more: Vec<Record>,
}

fn content() -> Content {
    let long = common::Chain::new(41);
    let short = common::Chain::new(42);
    let mut records = vec![
        long.record(&long.founding, Shelf::Accepted),
        short.record(&short.founding, Shelf::Accepted),
    ];
    let mut previous = short.founding.clone();
    for salt in 0..4 {
        previous = short.after(&previous, salt);
        records.push(short.record(&previous, Shelf::Accepted));
    }
    let mut previous = long.founding.clone();
    for at in 2..=LONG {
        if at % 50 == 0 {
            records.push(long.record(&long.after(&previous, at + (1 << 30)), Shelf::Quarantined));
        }
        previous = long.after(&previous, at);
        let shelf = if at % 40 == 0 {
            Shelf::Held
        } else {
            Shelf::Accepted
        };
        records.push(long.record(&previous, shelf));
    }
    // The last commits are of one entry each, as a node makes them, so the
    // spare commit slot still names a whole older state.
    let tail = records.split_off(records.len() - 5);
    let mut batches: Vec<Vec<Record>> = records.chunks(40).map(<[Record]>::to_vec).collect();
    batches.extend(tail.into_iter().map(|record| vec![record]));
    let mut more = Vec::new();
    for salt in 0..200 {
        previous = long.after(&previous, salt + (1 << 31));
        more.push(long.record(&previous, Shelf::Accepted));
    }
    Content {
        long,
        short,
        batches,
        more,
    }
}

/// The bytes of the finished journal, closed, and as a killed process leaves
/// it, with every commit reported and nothing closed.
fn build(content: &Content) -> (Vec<u8>, Vec<u8>) {
    let memory = common::Memory::of(Vec::new());
    let mut journal = RedbJournal::open_backend(memory.clone(), Options::default())
        .unwrap_or_else(|error| panic!("{error}"));
    journal.start().unwrap_or_else(|error| panic!("{error}"));
    for batch in &content.batches {
        journal
            .commit(batch.clone())
            .unwrap_or_else(|error| panic!("{error}"));
    }
    let killed = memory.bytes().clone();
    drop(journal);
    let closed = memory.bytes().clone();
    (closed, killed)
}

/// Every right answer, worked out from the entries and not from a journal.
struct Truth {
    by_id: BTreeMap<EntryId, Record>,
    by_place: BTreeMap<(ChainId, Sequence), Vec<Record>>,
    tops: BTreeMap<ChainId, Sequence>,
    forks: Vec<(ChainId, Sequence)>,
    aside: Vec<Record>,
}

fn truth(content: &Content) -> Truth {
    let by_id: BTreeMap<EntryId, Record> = content
        .batches
        .iter()
        .flatten()
        .map(|record| (record.header().id(), record.clone()))
        .collect();
    let mut by_place: BTreeMap<_, Vec<Record>> = BTreeMap::new();
    let mut tops = BTreeMap::new();
    for record in by_id.values() {
        let chain = record.header().chain();
        by_place
            .entry((chain, record.number()))
            .or_default()
            .push(record.clone());
        let top = tops.entry(chain).or_insert_with(|| record.number());
        *top = (*top).max(record.number());
    }
    let forks = by_place
        .iter()
        .filter(|(_, records)| records.len() > 1)
        .map(|(place, _)| *place)
        .collect();
    let aside = by_id
        .values()
        .filter(|record| record.shelf != Shelf::Accepted)
        .cloned()
        .collect();
    Truth {
        by_id,
        by_place,
        tops,
        forks,
        aside,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    /// `open` refused and left the storage as it was.
    Refused,
    /// `open` refused and changed the storage.
    RefusedChanged,
    /// It opened, and every answer and a later write were right.
    Harmless,
    /// It opened, and a call failed.
    FailedLater,
    /// It opened, and a call gave a wrong answer.
    Wrong,
    /// It opened, and a chain's top is below the last entry reported.
    Reuse,
    /// The process ended.
    Abort,
    /// The flip took longer than the parent waits.
    Hang,
}

const OUTCOMES: [Outcome; 8] = [
    Outcome::Refused,
    Outcome::RefusedChanged,
    Outcome::Harmless,
    Outcome::FailedLater,
    Outcome::Wrong,
    Outcome::Reuse,
    Outcome::Abort,
    Outcome::Hang,
];

/// Notes one answer against the right one.
fn note<T: PartialEq, E>(worst: &mut Outcome, answer: Result<T, E>, right: &T) {
    let this = match answer {
        Ok(answer) if answer == *right => return,
        Ok(_) => Outcome::Wrong,
        Err(_) => Outcome::FailedLater,
    };
    *worst = (*worst).max(this);
}

fn try_flip(content: &Content, truth: &Truth, bytes: &[u8]) -> Outcome {
    let memory = common::Memory::of(bytes.to_vec());
    let mut journal = match RedbJournal::open_backend(memory.clone(), Options::default()) {
        Ok(journal) => journal,
        Err(OpenError::Locked) => panic!("nothing else holds this storage"),
        Err(_) if memory.bytes().as_slice() == bytes => return Outcome::Refused,
        Err(_) => return Outcome::RefusedChanged,
    };
    let mut worst = Outcome::Harmless;
    for (chain, right) in &truth.tops {
        match journal.top(chain) {
            Ok(top) if top < Some(*right) => return Outcome::Reuse,
            answer => note(&mut worst, answer, &Some(*right)),
        }
    }
    for (id, right) in &truth.by_id {
        note(&mut worst, journal.entry(id), &Some(right.clone()));
    }
    for ((chain, number), right) in &truth.by_place {
        note(&mut worst, journal.at(chain, *number), right);
    }
    note(&mut worst, journal.forks(), &truth.forks);
    note(&mut worst, journal.set_aside(), &truth.aside);
    note(
        &mut worst,
        journal.chains(),
        &truth.tops.keys().copied().collect(),
    );
    note(&mut worst, journal.start().map(|starts| starts.0), &2);
    note(&mut worst, journal.commit(content.more.clone()), &());
    drop(journal);
    match RedbJournal::open_backend(memory, Options::default()) {
        Ok(journal) => {
            for entry in truth.by_id.values().map(Record::header) {
                let found = journal.entry(&entry.id()).map(|found| found.is_some());
                note(&mut worst, found, &true);
            }
            let last = &content.more[content.more.len() - 1];
            let chain = content.long.founding.header().chain();
            let top = journal.top(&chain).map(|top| top.map(Sequence::get));
            note(
                &mut worst,
                top,
                &Some(LONG + u64::try_from(content.more.len()).unwrap_or(0)),
            );
            let found = journal.entry(&last.header().id()).map(|r| r.is_some());
            note(&mut worst, found, &true);
        }
        Err(_) => worst = worst.max(Outcome::FailedLater),
    }
    worst
}

/// Flips of bits in the header, in the numbers and ids of the index entries,
/// and at the start of every page, where its kind and offsets are.
fn targeted(bytes: &[u8], content: &Content) -> Vec<usize> {
    let mut places: Vec<usize> = (0..HEADER).collect();
    for chain in [&content.long, &content.short] {
        let id = chain.founding.header().chain().to_string();
        for at in common::find_all(bytes, id.as_bytes()) {
            places.extend(at + id.len() - 2..at + id.len() + 8);
        }
    }
    for page in 1..bytes.len() / PAGE {
        let start = page * PAGE;
        if bytes[start..start + PAGE].iter().any(|&byte| byte != 0) {
            places.extend(start..start + 12);
        }
    }
    places.sort_unstable();
    places.dedup();
    places
        .into_iter()
        .filter(|&at| at < bytes.len())
        .flat_map(|at| (0..8).map(move |bit| at * 8 + bit))
        .collect()
}

/// The child. It does nothing unless the parent starts it.
#[test]
#[ignore = "run by no_flip_reuses_a_number_or_ends_the_process as a child process"]
fn child_flips() {
    let (Some(file), Some(list)) = (std::env::var_os(FILE), std::env::var_os(LIST)) else {
        return;
    };
    std::thread::spawn(|| {
        std::thread::sleep(LIFE);
        std::process::exit(3);
    });
    let from: usize = std::env::var(FROM)
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(0);
    let content = content();
    let truth = truth(&content);
    let base = std::fs::read(file).unwrap_or_else(|error| panic!("{error}"));
    let list = std::fs::read_to_string(list).unwrap_or_else(|error| panic!("{error}"));
    for (at, line) in list.lines().enumerate().skip(from) {
        let bit: usize = line.parse().unwrap_or_else(|error| panic!("{error}"));
        let mut bytes = base.clone();
        bytes[bit / 8] ^= 1 << (bit % 8);
        let outcome = try_flip(&content, &truth, &bytes);
        let code = OUTCOMES.iter().position(|&known| known == outcome);
        println!("{MARK}{at} {}", code.unwrap_or(usize::MAX));
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn spawn(file: &Path, list: &Path, from: usize) -> (Running, mpsc::Receiver<(usize, usize)>) {
    let exe = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
    // The shell only turns core dumps off, and becomes the child.
    let mut child = Command::new("sh")
        .args(["-c", "ulimit -c 0; exec \"$0\" \"$@\""])
        .arg(exe)
        .args(["--exact", "child_flips", "--ignored", "--nocapture"])
        .env(FILE, file)
        .env(LIST, list)
        .env(FROM, from.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|error| panic!("{error}"));
    let stdout = child.stdout.take().unwrap_or_else(|| panic!("no stdout"));
    let (send, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let parsed = line
                .find(MARK)
                .and_then(|at| line.get(at + MARK.len()..))
                .and_then(|text| text.split_once(' '))
                .and_then(|(at, code)| Some((at.parse().ok()?, code.parse().ok()?)));
            if parsed.is_some_and(|parsed| send.send(parsed).is_err()) {
                break;
            }
        }
    });
    (Running(child), lines)
}

/// Runs every flip of `bits` on `bytes` and returns what each did.
fn run(folder: &Path, name: &str, bytes: &[u8], bits: &[usize]) -> Vec<Outcome> {
    let file = folder.join(format!("{name}.redb"));
    let list = folder.join(format!("{name}.list"));
    std::fs::write(&file, bytes).unwrap_or_else(|error| panic!("{error}"));
    let text: Vec<String> = bits.iter().map(ToString::to_string).collect();
    std::fs::write(&list, text.join("\n")).unwrap_or_else(|error| panic!("{error}"));
    let mut outcomes = Vec::new();
    while outcomes.len() < bits.len() {
        let (child, lines) = spawn(&file, &list, outcomes.len());
        let started = Instant::now();
        let ended = loop {
            match lines.recv_timeout(PATIENCE) {
                Ok((at, code)) => {
                    assert_eq!(at, outcomes.len(), "the child skipped a flip");
                    outcomes.push(OUTCOMES[code]);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break Outcome::Hang,
                Err(mpsc::RecvTimeoutError::Disconnected) => break Outcome::Abort,
            }
        };
        drop(child);
        if outcomes.len() < bits.len() && started.elapsed() < LIFE {
            println!("{name}: bit {} ended as {ended:?}", bits[outcomes.len()]);
            outcomes.push(ended);
        }
    }
    outcomes
}

fn tally(name: &str, bits: &[usize], outcomes: &[Outcome]) {
    let counts: Vec<String> = OUTCOMES
        .iter()
        .map(|kind| {
            let count = outcomes.iter().filter(|found| *found == kind).count();
            format!("{kind:?} {count}")
        })
        .collect();
    println!("{name}: {} flips: {}", bits.len(), counts.join(", "));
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

#[test]
fn no_flip_reuses_a_number_or_ends_the_process() {
    let setting = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(default)
    };
    let every = setting(EVERY, 400);
    let random = setting(RANDOM, 100);
    let dir = common::scratch();
    let content = content();
    let (closed, killed) = build(&content);
    let mut rng = Rng(0x0dd0_beef_cafe_f00d);
    for (name, bytes) in [("closed", &closed), ("killed", &killed)] {
        let mut bits = targeted(bytes, &content);
        // Always the flags, and a sample of the rest.
        bits.retain(|&bit| bit / 8 == GOD_BYTE || rng.below(every) == 0);
        let scattered: Vec<usize> = (0..random.div_ceil(2))
            .map(|_| rng.below(bytes.len() * 8))
            .collect();
        for (kind, bits) in [("targeted", bits), ("random", scattered)] {
            let name = format!("{name}-{kind}");
            let outcomes = run(dir.path(), &name, bytes, &bits);
            tally(&name, &bits, &outcomes);
            for (bit, outcome) in bits.iter().zip(&outcomes) {
                assert!(
                    matches!(outcome, Outcome::Refused | Outcome::Harmless),
                    "{name}: byte {}, bit {}: {outcome:?}",
                    bit / 8,
                    bit % 8
                );
            }
        }
    }
}
