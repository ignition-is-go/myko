//! A disk that holds its commits, or refuses them: what a flush and a write
//! report while it does.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::significant_drop_tightening,
    clippy::similar_names
)]

mod common;

use std::{
    num::NonZeroU64,
    sync::{Arc, Condvar, Mutex, atomic::Ordering},
    time::Duration,
};

use common::note::StoreNote;
use myko::{prelude::*, wire::MEvent};
use myko_entry::{ChainId, EntryId, Sequence, Starts};
use myko_journal::{Journal, JournalError, MemoryJournal, Record};
use myko_node_store::{DataFolder, NodeStore, StoreOptions};
use myko_server::DurableStore as _;

/// How long a test waits to be sure something did not happen.
const QUIET: Duration = Duration::from_millis(400);

#[derive(Default)]
struct Disk {
    hold: bool,
    /// Held commits that may pass anyway, one each.
    passes: u32,
    /// Times a commit began to wait on the hold.
    holds: u64,
    fail: bool,
    /// Records the disk took in.
    committed: usize,
}

#[derive(Default)]
struct Control {
    disk: Mutex<Disk>,
    moved: Condvar,
}

impl Control {
    fn set(&self, change: impl FnOnce(&mut Disk)) {
        change(&mut self.disk.lock().unwrap());
        self.moved.notify_all();
    }

    /// Waits until the hold has stopped `count` commits in all.
    fn until_holds(&self, count: u64) {
        let mut disk = self.disk.lock().unwrap();
        while disk.holds < count {
            disk = self.moved.wait(disk).unwrap();
        }
    }

    fn committed(&self) -> usize {
        self.disk.lock().unwrap().committed
    }
}

/// Lets every held commit through when dropped, so a failed assertion
/// does not leave the store's close waiting on the hold.
struct Release(Arc<Control>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.set(|disk| {
            disk.hold = false;
            disk.fail = false;
        });
    }
}

/// A journal in memory whose commits a test can hold or make fail.
struct HeldJournal {
    inner: MemoryJournal,
    control: Arc<Control>,
}

impl Journal for HeldJournal {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        let mut disk = self.control.disk.lock().unwrap();
        if disk.hold && disk.passes == 0 {
            disk.holds += 1;
            self.control.moved.notify_all();
        }
        while disk.hold && disk.passes == 0 {
            disk = self.control.moved.wait(disk).unwrap();
        }
        if disk.hold {
            disk.passes -= 1;
        }
        if disk.fail {
            return Err(JournalError("the disk refused the commit".to_owned()));
        }
        disk.committed += batch.len();
        drop(disk);
        self.inner.commit(batch)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.inner.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.inner.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.inner.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.inner.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.inner.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.inner.set_aside()
    }
}

fn open(name: &str, options: StoreOptions) -> (Arc<NodeStore>, Arc<Control>, std::path::PathBuf) {
    let path = common::folder(name);
    let control = Arc::new(Control::default());
    let journal = HeldJournal {
        inner: MemoryJournal::default(),
        control: Arc::clone(&control),
    };
    let store = NodeStore::start(DataFolder::open(&path).unwrap(), journal, options).unwrap();
    (Arc::new(store), control, path)
}

fn note(id: &str) -> MEvent {
    let row = StoreNote {
        id: id.into(),
        title: id.into(),
        body: String::new(),
        rank: 1,
    };
    MEvent::set_from_value(
        StoreNote::entity_name_static(),
        serde_json::to_value(row).unwrap(),
        "test",
    )
}

/// Runs `work` on a thread, and returns a receiver for its result.
fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> flume::Receiver<T> {
    let (done, result) = flume::bounded(1);
    std::thread::spawn(move || drop(done.send(work())));
    result
}

fn close(store: Arc<NodeStore>, path: &std::path::Path) {
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn a_flush_does_not_return_and_nothing_is_durable_while_the_commit_is_held() {
    let (store, control, path) = open("held-commit", StoreOptions::default());
    let _release = Release(Arc::clone(&control));
    let founding = control.committed();
    let persister = store.persister();
    let health = persister.health();
    let persisted = health.total_persisted.load(Ordering::SeqCst);

    // The node's thread stalls on the commit of a first write, so the next
    // writes and the flush's barrier wait together and meet the store as
    // one group, whose commit is then held too.
    control.set(|disk| disk.hold = true);
    persister.persist(note("n0")).unwrap();
    control.until_holds(1);
    for id in ["n1", "n2", "n3"] {
        persister.persist(note(id)).unwrap();
    }
    let flushing = {
        let store = Arc::clone(&store);
        spawn(move || store.flush())
    };
    std::thread::sleep(QUIET);
    control.set(|disk| disk.passes = 1);
    control.until_holds(2);

    assert!(
        flushing.recv_timeout(QUIET).is_err(),
        "the flush returned while the commit was held"
    );
    assert_eq!(
        health.total_persisted.load(Ordering::SeqCst),
        persisted + 1,
        "a write was reported durable while its commit was held"
    );
    assert_eq!(control.committed(), founding + 1);

    control.set(|disk| disk.hold = false);
    flushing.recv().unwrap().unwrap();
    assert_eq!(health.total_persisted.load(Ordering::SeqCst), persisted + 4);
    assert_eq!(control.committed(), founding + 4);
    close(store, &path);
}

#[test]
fn a_failed_commit_fails_the_flush_and_later_writes_until_a_flush_succeeds() {
    let (store, control, path) = open("failed-commit", StoreOptions::default());
    let founding = control.committed();
    let persister = store.persister();

    control.set(|disk| disk.fail = true);
    persister.persist(note("n1")).unwrap();
    let refused = store.flush().unwrap_err();
    assert!(refused.contains("refused the commit"), "{refused}");

    let refused = persister.persist(note("n2")).unwrap_err().message;
    assert!(refused.contains("last commit failed"), "{refused}");
    assert!(store.flush().is_err(), "a flush passed on a failing disk");
    assert!(persister.persist(note("n3")).is_err());
    assert_eq!(control.committed(), founding);

    control.set(|disk| disk.fail = false);
    store.flush().unwrap();
    assert_eq!(
        control.committed(),
        founding + 1,
        "the waiting write is on the disk"
    );
    persister.persist(note("n4")).unwrap();
    store.flush().unwrap();
    assert_eq!(control.committed(), founding + 2);
    assert_eq!(store.status().unwrap().pending, 0);
    close(store, &path);
}

#[test]
fn past_the_pending_limit_a_write_blocks_until_the_disk_catches_up_and_none_is_lost() {
    let options = StoreOptions {
        max_pending: NonZeroU64::new(2),
    };
    let (store, control, path) = open("pending-limit", options);
    let _release = Release(Arc::clone(&control));
    let founding = control.committed();
    let persister = store.persister();

    control.set(|disk| disk.hold = true);
    persister.persist(note("n1")).unwrap();
    persister.persist(note("n2")).unwrap();
    let blocked = {
        let persister = store.persister();
        spawn(move || persister.persist(note("n3")).map_err(|error| error.message))
    };
    assert!(
        blocked.recv_timeout(QUIET).is_err(),
        "a write past the limit did not wait"
    );

    control.set(|disk| disk.hold = false);
    blocked.recv().unwrap().unwrap();
    store.flush().unwrap();
    assert_eq!(control.committed(), founding + 3, "a write was lost");
    assert_eq!(store.status().unwrap().pending, 0);
    close(store, &path);
}
