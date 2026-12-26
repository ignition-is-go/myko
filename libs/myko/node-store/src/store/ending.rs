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
        GroupedWrite, HistoryEntityKey, HistoryFilter, HistoryReplayProvider as _, Persister as _,
    },
    wire::{MEvent, QueryWindow},
};
use myko_journal::JournalError;
use myko_journal_redb::{Options, RedbJournal};
use serde_json::json;

use super::{EventRecord, Lost, NodeStore, Readers, Request, Step, StoreOptions, Work, Write};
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

/// The files are on a real disk, which can take more than a second for one
/// flush while others write to it.
const LIMIT: Duration = Duration::from_secs(3);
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
            flush_limit: Some(LIMIT),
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
    // What a flush said is not said again, and is not taken off what is lost.
    opened.accept_what_is_refused();
    opened.store.flush().unwrap_err();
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
    /// finds out.
    fn accept_what_is_refused(&self) {
        let mut event = note("bad");
        event.item = json!({"title": "it has no id"});
        let record = EventRecord {
            event,
            provenance: None,
        };
        let persister = &self.store.persister;
        let mut state = persister.gate.lock();
        let write = Work::Write(Box::new(Write {
            record,
            preview: None,
        }));
        persister.hand_over(&state, Request::Work(write)).unwrap();
        persister.gate.accepted(&mut state);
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
    assert!(took >= LIMIT && took < LIMIT * 2, "{took:?}: {error}");
}

/// Each part takes most of the limit, and all of them take longer than it.
#[test]
fn a_close_goes_on_for_as_long_as_files_are_let_go() {
    let opened = open("ending-slow-files");
    let part = LIMIT * 7 / 10;
    opened.store.history.remakes_for(part);
    hold_index(&opened.store).ends_after(part * 2);
    hold_journal(&opened).ends_after(part * 3);
    let (closed, took) = opened.close();
    assert_eq!(closed, Ok(()));
    assert!(took > LIMIT * 2, "too fast to show anything: {took:?}");
    opened.end();
}

/// A large store takes long to free its memory, and no disk is in that.
#[test]
fn a_close_does_not_wait_for_memory_to_be_freed() {
    let opened = open("ending-memory");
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

/// Every combination of what can go wrong is in the one error, and nothing
/// else is.
#[test]
fn a_close_says_all_that_went_wrong() {
    const REFUSED: &str = "1 write(s) since the last flush were refused, the first with: ";
    const LOST: &str = "1 accepted write(s) are not on the disk: ";
    const HANGS: &str = "the disk did not let go of the history index for 3s";
    for (lost, refused, hangs) in (0..8).map(|n| (n & 1 > 0, n & 2 > 0, n & 4 > 0)) {
        let opened = open("ending-all");
        if refused {
            opened.accept_what_is_refused();
        }
        if lost {
            // The journal is gone and does not open again.
            opened.journal.close();
            opened.store.persister.persist(note("n2")).unwrap();
        }
        let index = hangs.then(|| hold_index(&opened.store));
        let (closed, _) = opened.close();
        let case = format!("lost {lost}, refused {refused}, hangs {hangs}: {closed:?}");
        println!("{case}");
        let said = closed.err().unwrap_or_default();
        assert_eq!(said.contains(LOST), lost, "{case}");
        assert_eq!(said.contains("the disk is away"), lost, "{case}");
        assert_eq!(said.contains(REFUSED), refused, "{case}");
        assert_eq!(said.contains(HANGS), hangs, "{case}");
        // What is there is not said to be lost, and the other way round.
        let whole = "every accepted write is on the disk; ";
        assert_eq!(said.contains(whole), hangs && !lost && !refused, "{case}");
        let rest = "every other accepted write is on the disk";
        assert_eq!(said.contains(rest), refused && !lost, "{case}");
        drop(index);
        opened.end();
    }
}

/// A write that was refused and one that the disk does not take are in one
/// group. Only the second is lost.
#[test]
fn a_refused_write_is_not_counted_as_lost() {
    let opened = open("ending-counted");
    let persister = &opened.store.persister;
    // The thread waits for the index after this commit, so the next two writes
    // are one group.
    let next = opened.store.status().head.unwrap().number.next().unwrap();
    let index = hold_index(&opened.store);
    persister.persist(note("n2")).unwrap();
    let deadline = Instant::now() + PATIENCE;
    while opened
        .journal
        .at(&opened.store.chain(), next)
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline, "the write is not stored");
        std::thread::sleep(Duration::from_millis(1));
    }
    opened.journal.close();
    opened.accept_what_is_refused();
    persister.persist(note("n3")).unwrap();
    drop(index);
    let (closed, _) = opened.close();
    let error = closed.unwrap_err();
    assert!(error.contains("1 accepted write(s) are not on"), "{error}");
    assert!(error.contains("1 write(s) since the last"), "{error}");
    opened.end();
}

/// The last commit hangs, and a write before it was refused.
#[test]
fn a_close_that_gives_up_in_a_commit_says_what_was_refused_before() {
    let opened = open("ending-commit");
    opened.accept_what_is_refused();
    // The refusal is counted before the disk hangs.
    let deadline = Instant::now() + PATIENCE;
    while opened.store.status().pending > 0 {
        assert!(Instant::now() < deadline, "the write is not done with");
        std::thread::sleep(Duration::from_millis(1));
    }
    let journal = hold_journal(&opened);
    opened.store.persister.persist(note("n2")).unwrap();
    let (closed, _) = opened.close();
    let error = closed.unwrap_err();
    assert!(error.contains("1 accepted write(s) are not on"), "{error}");
    assert!(error.contains("nothing reached the disk for 3s"), "{error}");
    assert!(error.contains("1 write(s) since the last"), "{error}");
    drop(journal);
    opened.end();
}

/// Somebody who waits for a group is told about the group alone, so a write
/// that was refused before it is still said by the close.
#[test]
fn a_group_does_not_take_the_refusal_of_another_write() {
    let opened = open("ending-group");
    opened.accept_what_is_refused();
    let group = vec![GroupedWrite {
        record: EventRecord {
            event: note("n2"),
            provenance: None,
        },
        preview: None,
    }];
    let stored = Arc::clone(&opened.store.persister).persist_whole(group, None);
    stored.and_then(|stored| stored()).unwrap();
    let (closed, _) = opened.close();
    let error = closed.unwrap_err();
    assert!(error.contains("1 write(s) since the last"), "{error}");
    opened.end();
}

/// A reader that the disk blocks is told that the store is closed, once the
/// close has given up on the file that it reads.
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
