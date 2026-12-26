//! The end of a close: what it waits for, and what it says went wrong.

#![allow(clippy::unwrap_used, clippy::panic, clippy::arithmetic_side_effects)]

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use myko::{
    server::{
        HistoryEntityKey, HistoryFilter, HistoryReplayProvider as _, Operation, Persister as _,
    },
    wire::{MEvent, QueryWindow},
};
use myko_journal::JournalError;
use myko_journal_redb::{Options, RedbJournal};
use serde_json::json;

use super::{
    Batch, EventRecord, LetGo, Lost, NodeStore, Readers, Request, Step, StoreOptions, Thread, Write,
};
use crate::{
    folder::DataFolder,
    grouped::{Grouped, Stored},
};

mod row {
    use myko::prelude::*;

    #[myko_item]
    pub struct EndingNote {
        pub title: String,
    }
}

/// The limit where a file is held for good. What comes before that file is
/// closed within it, and the files can be on a real disk, which can take more
/// than a second for one flush while others write to it.
const LIMIT: Duration = Duration::from_secs(5);
/// The longest a test waits for something that must happen.
const PATIENCE: Duration = Duration::from_secs(120);

/// Something in use until this is dropped, as by a disk that hangs.
struct Held(#[allow(dead_code, reason = "its drop ends the hold")] flume::Sender<()>);

impl Held {
    /// Ends the hold after `delay`.
    fn ends_after(self, delay: Duration) {
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            drop(self);
        });
    }
}

fn hold_index(store: &Arc<NodeStore>) -> Held {
    let ((release, released), (began, begins)) = (flume::bounded(0), flume::bounded(1));
    let history = Arc::clone(&store.history);
    std::thread::spawn(move || {
        let index = history.hold_index();
        began.send(()).unwrap();
        released.recv().unwrap_err();
        drop(index);
    });
    begins.recv().unwrap();
    Held(release)
}

fn hold_journal(store: &Opened) -> Held {
    let ((release, released), (began, begins)) = (flume::bounded(0), flume::bounded(1));
    let journal = Arc::clone(&store.journal);
    std::thread::spawn(move || {
        let journal = journal.hold();
        began.send(()).unwrap();
        released.recv().unwrap_err();
        drop(journal);
    });
    begins.recv().unwrap();
    Held(release)
}

/// Takes as long to free as the test says.
struct Memory {
    freed: Arc<AtomicBool>,
    until: flume::Receiver<()>,
}

impl Drop for Memory {
    fn drop(&mut self) {
        let _ = self.until.recv_timeout(PATIENCE);
        self.freed.store(true, Ordering::SeqCst);
    }
}

struct Opened {
    store: Arc<NodeStore>,
    journal: Arc<Stored<RedbJournal>>,
    path: PathBuf,
    /// Whether the thread has freed its memory.
    freed: Arc<AtomicBool>,
    /// The memory is freed once this is dropped.
    memory: Held,
}

/// A store with one row on the disk.
fn open(name: &str) -> Opened {
    open_with(name, LIMIT)
}

/// As [`open`], where the disk has `limit` for each thing. A test that expects
/// the disk to be done with all gives it more than a slow one takes.
fn open_with(name: &str, limit: Duration) -> Opened {
    let path = crate::test_folder(name).unwrap();
    let folder = DataFolder::open(&path).unwrap();
    let journal = RedbJournal::open(folder.journal_file(), Options::default()).unwrap();
    let freed = Arc::<AtomicBool>::default();
    let (release, until) = flume::bounded(0);
    let memory = Memory {
        freed: Arc::clone(&freed),
        until,
    };
    let reopen = move || {
        let _held = &memory;
        Err(JournalError("the disk is away".to_owned()))
    };
    let journal = Grouped::reopening(journal, Box::new(reopen));
    let stored = Arc::new(journal.stored());
    let store = NodeStore::start_until(
        folder,
        journal,
        StoreOptions {
            flush_limit: Some(limit),
            retry_delay: Duration::from_millis(20),
            ..StoreOptions::default()
        },
        Readers::default(),
        Step::Marked,
        Lost::default(),
    )
    .unwrap();
    let opened = Opened {
        store: Arc::new(store),
        journal: stored,
        path,
        freed,
        memory: Held(release),
    };
    opened.store.persister.persist(note("n1")).unwrap();
    opened.store.flush().unwrap();
    opened
}

impl Opened {
    /// What a close returns, and how long it took.
    fn close(&self) -> (Result<(), String>, Duration) {
        let began = Instant::now();
        let (done, closed) = flume::bounded(1);
        let store = Arc::clone(&self.store);
        std::thread::spawn(move || drop(done.send(store.close())));
        let closed = closed.recv_timeout(PATIENCE).unwrap();
        let took = began.elapsed();
        assert_eq!(self.store.close(), closed, "a later close says the same");
        (closed, took)
    }

    /// Accepts a write that no entry can say, which only the node's thread
    /// finds out. The persister refuses such a row before it has a place.
    fn accept_what_is_refused(&self) {
        let mut event = note("bad");
        event.item = json!({"title": "it has no id"});
        self.accept(vec![event]);
    }

    /// Accepts writes that the node's thread takes over together.
    fn accept(&self, events: Vec<MEvent>) {
        let persister = &self.store.persister;
        let mut state = persister.gate.lock();
        for event in events {
            let record = EventRecord {
                event,
                provenance: None,
            };
            let writes = vec![Write {
                record,
                replaces: myko::server::Replaces::Unknown,
                preview: None,
            }];
            let part_of = None;
            let batch = Batch { writes, part_of };
            state.queue.push(Request::Write(None, batch));
            persister.gate.accepted(&mut state);
        }
        persister.gate.queued(&mut state, true);
        drop(state);
    }

    /// Waits until the node's thread works on all that was accepted. What comes
    /// next is not in the same commit.
    fn until_taken_over(&self) {
        self.until("the writes were not taken over", |store| {
            store.persister.gate.lock().queue.is_empty()
        });
    }

    fn until(&self, what: &str, done: impl Fn(&NodeStore) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done(&self.store) {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn end(self) {
        drop(self.memory);
        drop(self.store);
        let deadline = Instant::now() + PATIENCE;
        while !self.freed.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the thread did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::fs::remove_dir_all(&self.path).unwrap();
    }
}

fn note(id: &str) -> MEvent {
    MEvent::set_from_value("EndingNote", json!({"id": id, "title": id}), "test")
}

/// Asserts that a close gave up one limit after the disk stopped, and says so
/// of `file`.
fn assert_gave_up(closed: &Result<(), String>, took: Duration, file: &str) {
    let error = closed.as_ref().unwrap_err();
    assert!(error.contains(file), "{error}");
    assert!(took >= LIMIT && took < LIMIT * 3, "{took:?}: {error}");
}

/// Each part takes a part of the limit, and all of them take longer than it.
/// No disk is in this, because how long a real one takes is not known.
#[test]
fn the_limit_is_for_each_thing_that_is_let_go_and_not_for_all() {
    let part = LIMIT * 4 / 10;
    let (done, files) = flume::unbounded();
    let handle = std::thread::spawn(move || {
        for what in [LetGo::Remake, LetGo::Index, LetGo::Journal] {
            std::thread::sleep(part);
            done.send(what).unwrap();
        }
    });
    let began = Instant::now();
    let thread = Thread { handle, files };
    assert_eq!(thread.lets_go(Some(LIMIT)), Ok(()));
    let took = began.elapsed();
    assert!(took > LIMIT, "too fast to show anything: {took:?}");
}

/// The next thing is held until the one before it is said to be done.
#[test]
fn each_thing_is_said_to_be_let_go_before_the_next_one() {
    let opened = open("ending-each");
    let (remade, remakes) = flume::bounded::<()>(0);
    opened.store.history.remakes_until(remakes);
    let (index, journal) = (hold_index(&opened.store), hold_journal(&opened));
    let (say, said) = flume::unbounded();
    std::thread::scope(|scope| {
        let history = Arc::clone(&opened.store.history);
        scope.spawn(move || history.close_files(|what| say.send(what).unwrap()));
        let early = said.recv_timeout(Duration::from_millis(100));
        assert!(early.is_err(), "nothing held it");
        drop(remade);
        let next = || said.recv_timeout(PATIENCE).unwrap();
        assert!(matches!(next(), LetGo::Remake));
        drop(index);
        assert!(matches!(next(), LetGo::Index));
        drop(journal);
        assert!(matches!(next(), LetGo::Journal));
    });
    let (closed, _) = opened.close();
    assert_eq!(closed, Ok(()));
    opened.end();
}

/// A large store takes long to free its memory, and no disk is in that.
#[test]
fn a_close_does_not_wait_for_memory_to_be_freed() {
    let opened = open_with("ending-memory", PATIENCE);
    let (closed, _) = opened.close();
    assert_eq!(closed, Ok(()));
    assert!(!opened.freed.load(Ordering::SeqCst), "it waited");
    // Both files are free all the same.
    let again = RedbJournal::open(opened.path.join("journal.redb"), Options::default());
    drop(again.unwrap());
    opened.end();
}

#[test]
fn a_disk_that_hangs_in_the_index_ends_the_close_after_one_limit() {
    let opened = open("ending-index");
    let index = hold_index(&opened.store);
    let (closed, took) = opened.close();
    assert_gave_up(&closed, took, "the history index");
    drop(index);
    opened.end();
}

#[test]
fn a_disk_that_hangs_in_the_journal_ends_the_close_after_one_limit() {
    let opened = open("ending-journal");
    let journal = hold_journal(&opened);
    let (closed, took) = opened.close();
    assert_gave_up(&closed, took, "the journal");
    drop(journal);
    opened.end();
}

/// What a write says that the node refused after it had its place.
const REFUSED: &str = "it could not store a write that it had taken";

/// Every combination of what can go wrong is in the one error, and nothing
/// else is.
#[test]
fn a_close_says_all_that_went_wrong() {
    const HANGS: &str = "the disk did not let go of the history index for 5s";
    for (away, refused, hangs) in (0..8).map(|n| (n & 1 > 0, n & 2 > 0, n & 4 > 0)) {
        let opened = open_with("ending-all", if hangs || away { LIMIT } else { PATIENCE });
        // First, because a store that a refusal stops closes its files at once.
        let index = hangs.then(|| hold_index(&opened.store));
        let mut lost = 0;
        if refused {
            opened.accept_what_is_refused();
            lost += 1;
        }
        if away {
            // The journal is gone and does not open again.
            opened.journal.close();
            // A store that a refusal stopped takes nothing more in.
            lost += u64::from(opened.store.persister.persist(note("n2")).is_ok());
        }
        let (closed, _) = opened.close();
        let case = format!("away {away}, refused {refused}, hangs {hangs}: {closed:?}");
        println!("{case}");
        let said = closed.err().unwrap_or_default();
        let count = format!("{lost} accepted write(s) are not on the disk: ");
        assert_eq!(said.contains(&count), lost > 0, "{case}");
        // The refusal comes first in the order, and nothing after it is tried.
        let is_away = away && !refused;
        assert_eq!(said.contains("the disk is away"), is_away, "{case}");
        assert_eq!(said.contains(REFUSED), refused, "{case}");
        assert_eq!(said.contains(HANGS), hangs, "{case}");
        // What is there is not said to be lost, and the other way round.
        let whole = "every accepted write is on the disk; ";
        assert_eq!(said.contains(whole), hangs && lost == 0, "{case}");
        drop(index);
        opened.end();
    }
}

/// The disk hangs, a flush gives up, and the disk comes back. The write that
/// the node then refuses has nobody left who waits for it but the close.
#[test]
fn a_close_says_what_was_refused_after_a_flush_gave_up() {
    for closes_first in [false, true] {
        let opened = open("ending-after-flush");
        let journal = hold_journal(&opened);
        opened.accept(vec![note("n2")]);
        opened.until_taken_over();
        opened.accept_what_is_refused();
        let gave_up = opened.store.flush().unwrap_err();
        assert!(gave_up.contains("nothing reached the disk"), "{gave_up}");
        if closes_first {
            // Well within the limit of the close.
            journal.ends_after(LIMIT / 10);
        } else {
            drop(journal);
            opened.until("the store did not stop", |store| {
                store.persister.gate.is_down().is_some()
            });
        }
        let (closed, _) = opened.close();
        let error = closed.unwrap_err();
        assert!(error.contains("1 accepted write(s) are not on"), "{error}");
        assert!(error.contains(REFUSED), "{error}");
        opened.end();
    }
}

/// The close comes while the node's thread is at the write before the one that
/// it refuses. It then says so at once, and does not wait for a disk that has
/// nothing to do.
#[test]
fn a_close_that_meets_a_refusal_says_so_at_once() {
    let opened = open("ending-meets");
    let index = hold_index(&opened.store);
    // The first changes nothing, so who wrote the row last is looked up in the
    // index.
    let mut bad = note("bad");
    bad.item = json!({"title": "it has no id"});
    opened.accept(vec![note("n1"), bad]);
    opened.until_taken_over();
    let store = Arc::clone(&opened.store);
    let (done, closed) = flume::bounded(1);
    std::thread::spawn(move || drop(done.send(store.close())));
    opened.until("the close did not begin", |store| {
        store.persister.gate.lock().stop.is_some()
    });
    drop(index);
    let error = closed.recv_timeout(PATIENCE).unwrap().unwrap_err();
    assert!(error.contains(REFUSED), "{error}");
    assert!(!error.contains("nothing reached the disk"), "{error}");
    opened.end();
}

/// The disk hangs for good, so each read would keep a thread for good.
#[test]
fn a_read_after_a_close_that_gave_up_is_refused_without_a_thread() {
    let opened = open("ending-later-read");
    let journal = hold_journal(&opened);
    opened.store.persister.persist(note("n2")).unwrap();
    opened.close().0.unwrap_err();
    let before = opened.store.history.reads_begun();
    let mut feed = opened
        .store
        .history
        .subscribe_history(HistoryFilter::default())
        .unwrap();
    // The first poll only says that the feed is there.
    feed.poll(Duration::ZERO).unwrap();
    for _ in 0..10 {
        let told = opened.store.history.transaction_exists("t").unwrap_err();
        assert!(told.contains("is closed"), "{told}");
        let told = feed.poll(PATIENCE).map(drop).unwrap_err();
        assert!(told.contains("is closed"), "{told}");
    }
    assert_eq!(opened.store.history.reads_begun(), before);
    drop(journal);
    opened.end();
}

/// A command wrote a row and then reads the history, which the disk blocks. The
/// close tells it so at once, and does not first wait for its end.
#[test]
fn a_command_that_the_disk_blocks_in_a_read_does_not_hold_the_close() {
    let opened = open_with("ending-command-reads", PATIENCE);
    let index = hold_index(&opened.store);
    let (store, before) = (
        Arc::clone(&opened.store),
        opened.store.history.reads_begun(),
    );
    let (read, reads) = flume::bounded(1);
    let (told, answer) = flume::bounded(1);
    std::thread::spawn(move || {
        let ((), unstored) = Operation::run(|| {
            store.persister.persist(note("n2")).unwrap();
            read.send(store.history.transaction_exists("t")).unwrap();
        });
        told.send(unstored.wait()).unwrap();
    });
    opened.until("the command does not read", |store| {
        store.history.reads_begun() > before
    });
    let store = Arc::clone(&opened.store);
    let (done, closed) = flume::bounded(1);
    std::thread::spawn(move || drop(done.send(store.close())));
    // The index is still in use, and the limit of the close is far away.
    let refused = reads.recv_timeout(PATIENCE / 4).unwrap().unwrap_err();
    assert!(refused.contains("is closed"), "{refused}");
    drop(index);
    assert_eq!(answer.recv_timeout(PATIENCE).unwrap(), Ok(()));
    assert_eq!(closed.recv_timeout(PATIENCE).unwrap(), Ok(()));
    opened.end();
}

/// A reader that the disk blocks is told that the store is closed.
#[test]
fn a_reader_that_the_disk_blocks_returns_once_the_store_is_closed() {
    let opened = open("ending-reader");
    let journal = hold_journal(&opened);
    let (done, read) = flume::bounded(2);
    let (history, page) = (Arc::clone(&opened.store.history), done.clone());
    std::thread::spawn(move || {
        let key = HistoryEntityKey {
            item_type: "EndingNote".into(),
            item_id: "n1".into(),
        };
        let window = QueryWindow {
            offset: 0,
            limit: 1,
        };
        drop(page.send(history.entity_history_page(&key, &window).map(drop)));
    });
    let mut feed = opened
        .store
        .history
        .subscribe_history(HistoryFilter::default())
        .unwrap();
    feed.poll(Duration::ZERO).unwrap();
    std::thread::spawn(move || drop(done.send(feed.poll(PATIENCE).map(drop))));
    let early = read.recv_timeout(Duration::from_millis(200));
    assert!(early.is_err(), "nothing blocked it");
    let (closed, took) = opened.close();
    assert_gave_up(&closed, took, "the journal");
    for _ in 0..2 {
        let told = read.recv_timeout(PATIENCE).unwrap().unwrap_err();
        assert!(told.contains("is closed"), "{told}");
    }
    drop(journal);
    opened.end();
}
