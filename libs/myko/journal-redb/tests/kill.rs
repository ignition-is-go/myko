//! A child commits batches in a loop and is killed with SIGKILL at random
//! moments, most of them inside a commit. Every batch it reported as
//! committed must survive whole, byte for byte, and no part of an unreported
//! batch may show in any index. A second test kills a child while it makes a
//! new journal, and every file left at the journal's path must open. A third
//! starts two processes that open one new journal at once, kills them at
//! random moments, and requires that the file left behind opens. A fourth
//! needs no process: it opens what is left after every single write.
//!
//! A child tells the parent where it is with marked lines. The parent finds
//! the mark anywhere in a line, because the test harness may print its own
//! text before the child's on the same line, and a run that never sees a mark
//! fails rather than passing on nothing.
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
    clippy::exit,
    clippy::indexing_slicing
)]

mod common;

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use myko_entry::{Entry, Sequence};
use myko_journal::{Journal, Record, Shelf};
use myko_journal_redb::{OpenError, Options, RedbJournal, StorageBackend};

const CHILD: &str = "MYKO_JOURNAL_KILL_CHILD";
const KILLS: &str = "MYKO_JOURNAL_KILLS";
const CREATE_KILLS: &str = "MYKO_JOURNAL_CREATE_KILLS";
const RACE_ROUNDS: &str = "MYKO_JOURNAL_RACE_ROUNDS";
const GO: &str = "MYKO_JOURNAL_RACE_GO";
/// Starts every line the parent reads from a child. The control character
/// keeps it out of anything the test harness prints.
const MARK: &str = "\u{1e}journal-kill-child:";

/// How long the parent waits for one mark, and a child for its parent.
const PATIENCE: Duration = Duration::from_secs(60);

/// How long a committing child may live, whatever its parent does. The parent
/// kills it far sooner.
const LIFE: Duration = Duration::from_secs(120);

/// How many bytes one committing child may add to the journal.
const GROWTH: u64 = 256 << 20;

/// Prints one marked line to the parent.
fn tell(what: &str) {
    println!("{MARK}{what}");
}

/// The text after the mark, wherever in the line the mark is.
fn marked(line: &str) -> Option<&str> {
    line.find(MARK).and_then(|at| line.get(at + MARK.len()..))
}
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
    std::thread::spawn(|| {
        std::thread::sleep(LIFE);
        std::process::exit(3);
    });
    let size = || std::fs::metadata(&path).map_or(0, |meta| meta.len());
    let most = size() + GROWTH;
    let mut expected = Expected::new();
    let mut journal = RedbJournal::open(&path, Options::default())
        .unwrap_or_else(|error| panic!("child open: {error}"));
    let starts = journal.start().unwrap_or_else(|error| panic!("{error}"));
    tell(&format!("START {}", starts.0));
    let id = expected.chain.founding.header().chain();
    let stored = journal.top(&id).unwrap_or_else(|e| panic!("{e}"));
    let mut top = stored.map_or_else(
        || {
            tell("BEGIN 1 1");
            journal
                .commit(expected.records(1))
                .unwrap_or_else(|error| panic!("{error}"));
            tell("DONE 1 1");
            1
        },
        Sequence::get,
    );
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ u64::from(starts.0));
    loop {
        assert!(size() < most, "the parent left this child writing");
        let count = rng.below(MOST) + 1;
        let batch: Vec<Record> = (top + 1..=top + count)
            .flat_map(|at| expected.records(at))
            .collect();
        tell(&format!("BEGIN {} {}", top + 1, top + count));
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
        tell(&format!("DONE {} {}", top + 1, top + count));
        top += count;
    }
}

/// A child that makes a journal and then waits to be killed.
#[test]
#[ignore = "run by kill_during_creation as a child process"]
fn child_creates_until_killed() {
    let Some(path) = std::env::var_os(CHILD) else {
        return;
    };
    tell("READY");
    let journal = RedbJournal::open(&path, Options::default())
        .unwrap_or_else(|error| panic!("child open: {error}"));
    tell("OPENED");
    std::thread::sleep(Duration::from_secs(60));
    drop(journal);
}

/// A child that waits for the go file, opens the journal, says how that went,
/// and waits to be killed.
#[test]
#[ignore = "run by two_processes_create_at_once as a child process"]
fn child_races_to_open() {
    let (Some(path), Some(go)) = (std::env::var_os(CHILD), std::env::var_os(GO)) else {
        return;
    };
    tell("READY");
    let end = Instant::now() + PATIENCE;
    while !Path::new(&go).exists() {
        assert!(Instant::now() < end, "the parent never said go");
        std::hint::spin_loop();
    }
    let journal = match RedbJournal::open(&path, Options::default()) {
        Ok(mut journal) => {
            journal
                .start()
                .unwrap_or_else(|error| panic!("child start: {error}"));
            tell("OPENED");
            Some(journal)
        }
        Err(OpenError::Locked) => {
            tell("LOCKED");
            None
        }
        Err(error) => {
            tell(&format!("FAILED {error}"));
            None
        }
    };
    std::thread::sleep(Duration::from_secs(60));
    drop(journal);
}

/// A child process and the lines it prints. Dropping it kills the child, so a
/// test that fails never leaves one writing.
struct Running {
    child: Child,
    lines: mpsc::Receiver<String>,
    reader: Option<JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

fn spawn(test: &str, path: &Path) -> Running {
    spawn_with(test, path, None)
}

fn spawn_with(test: &str, path: &Path, go: Option<&Path>) -> Running {
    let exe = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
    let mut command = Command::new(exe);
    command
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env(CHILD, path);
    if let Some(go) = go {
        command.env(GO, go);
    }
    let mut child = command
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
    Running {
        child,
        lines,
        reader: Some(reader),
    }
}

impl Running {
    /// Kills the child with SIGKILL, requires that the signal killed it, and
    /// returns the lines not read yet.
    fn kill(mut self, what: &str) -> Vec<String> {
        self.child.kill().unwrap_or_else(|error| panic!("{error}"));
        let status = self.child.wait().unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            status.signal(),
            Some(9),
            "{what}: the child was not killed by SIGKILL: {status}"
        );
        if let Some(reader) = self.reader.take() {
            reader
                .join()
                .unwrap_or_else(|_| panic!("the reader panicked"));
        }
        self.lines.try_iter().collect()
    }

    /// Reads lines until a marked one starts with `word`, keeping every line
    /// read, and returns the marked text. Fails the test if none comes within
    /// [`PATIENCE`], however many other lines the child prints.
    fn wait_for(&self, word: &str, kept: &mut Vec<String>) -> String {
        let end = Instant::now() + PATIENCE;
        while let Ok(line) = self
            .lines
            .recv_timeout(end.saturating_duration_since(Instant::now()))
        {
            let found = marked(&line)
                .filter(|text| text.starts_with(word))
                .map(str::to_owned);
            kept.push(line);
            if let Some(text) = found {
                return text;
            }
            if Instant::now() >= end {
                break;
            }
        }
        let last = &kept[kept.len().saturating_sub(5)..];
        panic!(
            "the parent never saw the child's {word:?} mark; the child failed or its output \
             changed. The last lines read: {last:?}"
        );
    }
}

#[derive(Default)]
struct Seen {
    starts: Option<u32>,
    begun: Option<(u64, u64)>,
    done: Option<u64>,
}

fn read_child(lines: Vec<String>) -> Seen {
    let mut seen = Seen::default();
    for line in lines {
        let Some(text) = marked(&line) else {
            continue;
        };
        let words: Vec<&str> = text.split_whitespace().collect();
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
        let child = spawn("child_commits_until_killed", &path);
        // One kill in eight lands while the child may still be opening. The
        // rest land a little after a batch begins, so most land inside a
        // commit.
        let mut early = Vec::new();
        let waited = rng.below(8) != 0;
        if waited {
            for _ in 0..=rng.below(4) {
                child.wait_for("BEGIN", &mut early);
            }
            std::thread::sleep(Duration::from_micros(rng.below(3_000)));
        } else {
            std::thread::sleep(Duration::from_micros(rng.below(200_000)));
        }
        early.extend(child.kill(&format!("kill {kill_at}")));
        let seen = read_child(early);
        assert!(
            !waited || seen.starts.is_some(),
            "kill {kill_at}: the child began a batch but its start mark was not read"
        );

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

/// The byte and the bit of a redb 4.6.0 header that pick the commit to open.
const PRIMARY: (usize, u8) = (9, 1);

/// Storage that keeps a copy of itself after every change.
#[derive(Debug, Clone)]
struct Filmed {
    now: common::Memory,
    frames: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Filmed {
    fn frame(&self) {
        let now = self.now.bytes().clone();
        self.frames().push(now);
    }

    fn frames(&self) -> MutexGuard<'_, Vec<Vec<u8>>> {
        self.frames.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl StorageBackend for Filmed {
    fn len(&self) -> Result<u64, std::io::Error> {
        self.now.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), std::io::Error> {
        self.now.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), std::io::Error> {
        self.now.set_len(len)?;
        self.frame();
        Ok(())
    }

    fn sync_data(&self) -> Result<(), std::io::Error> {
        self.now.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), std::io::Error> {
        self.now.write(offset, data)?;
        self.frame();
        Ok(())
    }
}

/// Stops a journal after every single write it makes, through commits and a
/// close, and opens what is left. None is taken for damage, no reported entry
/// is lost, and no part of an unreported batch shows.
///
/// The last stop before redb switches to a commit has all of the commit, so
/// `open` must find it there. That fails if `open` stops looking, or if a new
/// redb moves the header fields it looks at.
#[test]
fn a_stop_after_any_write_opens() {
    let film = Filmed {
        now: common::Memory::of(Vec::new()),
        frames: Arc::default(),
    };
    let mut expected = Expected::new();
    let chain = expected.chain.founding.header().chain();
    let sizes = [1, 1, 40, 1, 3];
    let places: Vec<Vec<Record>> = (1..=sizes.iter().sum())
        .map(|at| expected.records(at))
        .collect();
    let mut journal = RedbJournal::open_backend(film.clone(), Options::default())
        .unwrap_or_else(|error| panic!("{error}"));
    let mut frames = 0_u32;
    let mut newer = 0;
    let mut check = |before: u64, after: u64| {
        let stops = std::mem::take(&mut *film.frames());
        let bits: Vec<u8> = stops
            .iter()
            .map(|bytes| bytes[PRIMARY.0] & PRIMARY.1)
            .collect();
        let mut tops = Vec::new();
        for bytes in stops {
            let journal = RedbJournal::open_backend(common::Memory::of(bytes), Options::default())
                .unwrap_or_else(|error| panic!("write {frames}, {before} to {after}: {error}"));
            let top = journal
                .top(&chain)
                .unwrap_or_else(|error| panic!("{error}"))
                .map_or(0, Sequence::get);
            assert!(
                top == before || top == after,
                "write {frames}: top {top}, neither {before} nor {after}"
            );
            newer += u32::from(before != after && top == after);
            for (at, want) in (1_u64..).zip(&places) {
                let found = journal
                    .at(&chain, number(at))
                    .unwrap_or_else(|error| panic!("{error}"));
                let want = if at <= top { want.as_slice() } else { &[] };
                assert!(found == want, "write {frames}: number {at} is not right");
            }
            tops.push(top);
            frames += 1;
        }
        if before != after {
            let switches: Vec<usize> = (1..bits.len())
                .filter(|&at| bits[at] != bits[at - 1])
                .collect();
            let [switch] = switches[..] else {
                panic!("{before} to {after}: redb switched commits at writes {switches:?}");
            };
            assert_eq!(
                tops[switch - 1],
                after,
                "the whole commit in the spare slot was not opened"
            );
        }
    };
    film.frames().clear();
    let mut top = 0;
    for size in sizes {
        let batch = places
            .iter()
            .flatten()
            .filter(|record| (top + 1..=top + size).contains(&record.number().get()))
            .cloned()
            .collect();
        journal
            .commit(batch)
            .unwrap_or_else(|error| panic!("{error}"));
        check(top, top + size);
        top += size;
    }
    drop(journal);
    check(top, top);
    println!("stops {frames}, opened on the unreported commit {newer}");
    assert!(newer > 0, "no stop fell after a whole commit");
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
        let child = spawn("child_creates_until_killed", &path);
        child.wait_for("READY", &mut Vec::new());
        std::thread::sleep(Duration::from_micros(rng.below(6_000)));
        child.kill(&format!("creation kill {kill_at}"));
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

#[test]
fn two_processes_create_at_once() {
    let rounds = count(RACE_ROUNDS, 20);
    let dir = common::scratch();
    let mut rng = Rng(0xfeed_face_cafe_beef);
    let (mut killed, mut both_reported) = (0_u32, 0_u32);
    for round in 0..rounds {
        let folder = dir.path().join(format!("round-{round}"));
        std::fs::create_dir_all(&folder).unwrap_or_else(|error| panic!("{error}"));
        let path = folder.join("journal.redb");
        let go = folder.join("go");
        let children: Vec<_> = (0..2)
            .map(|_| spawn_with("child_races_to_open", &path, Some(&go)))
            .collect();
        for child in &children {
            child.wait_for("READY", &mut Vec::new());
        }
        std::fs::write(&go, b"").unwrap_or_else(|error| panic!("{error}"));
        if round % 2 == 0 {
            // Kill one racer at a random moment and the other a little
            // later, so one can die while the other goes on.
            killed += 1;
            let mut children = children;
            if rng.below(2) == 0 {
                children.reverse();
            }
            for child in children {
                std::thread::sleep(Duration::from_micros(rng.below(20_000)));
                child.kill(&format!("race round {round}"));
            }
        } else {
            // Both finish: exactly one holds the journal, and the other is
            // told it is in use.
            both_reported += 1;
            let mut said: Vec<String> = children
                .iter()
                .map(|child| child.wait_for("", &mut Vec::new()))
                .collect();
            said.sort();
            assert_eq!(said, ["LOCKED", "OPENED"], "race round {round}");
            for child in children {
                child.kill(&format!("race round {round}"));
            }
        }
        let mut journal = RedbJournal::open(&path, Options::default()).unwrap_or_else(|error| {
            panic!("race round {round}: the journal does not open: {error}")
        });
        assert!(
            journal.start().is_ok(),
            "race round {round}: the journal does not take a start"
        );
        drop(journal);
        std::fs::remove_dir_all(&folder).ok();
    }
    println!(
        "race rounds {rounds}, unopenable 0, rounds with kills {killed}, rounds where both \
         reported {both_reported}"
    );
}
