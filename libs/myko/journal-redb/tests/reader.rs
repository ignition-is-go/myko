//! A second handle that only reads: a commit that the disk holds up does not
//! hold it up, it never sees a commit that is not durable, also not in the
//! order of the entries, and it refuses once a commit failed.
#![allow(
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::significant_drop_tightening
)]

mod common;

use std::{
    io::Error,
    sync::{Arc, Condvar, Mutex, mpsc},
    time::Duration,
};

use myko_entry::Sequence;
use myko_journal::{Journal as _, Ordered, Position, Shelf};
use myko_journal_redb::{Options, RedbJournal, StorageBackend};

const LIMIT: Duration = Duration::from_mins(1);

#[derive(Debug, Default)]
struct State {
    holds: bool,
    /// The next flush is of a longer file. redb makes that durable under a
    /// lock that reads take too, so it is not held.
    grew: bool,
    fails: bool,
    /// Flushes that wait.
    held: u32,
}

/// Storage whose flush a test can hold, and make fail.
#[derive(Debug, Clone)]
struct Slow {
    bytes: common::Memory,
    state: Arc<(Mutex<State>, Condvar)>,
}

impl Slow {
    fn set(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.0.lock().unwrap());
        self.state.1.notify_all();
    }

    fn until_held(&self) {
        let state = self.state.0.lock().unwrap();
        let (state, waited) = self
            .state
            .1
            .wait_timeout_while(state, LIMIT, |state| state.held == 0)
            .unwrap();
        drop(state);
        assert!(!waited.timed_out(), "no flush came");
    }
}

impl StorageBackend for Slow {
    fn len(&self) -> Result<u64, Error> {
        self.bytes.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        self.bytes.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), Error> {
        self.set(|state| state.grew = true);
        self.bytes.set_len(len)
    }
    fn sync_data(&self) -> Result<(), Error> {
        let mut state = self.state.0.lock().unwrap();
        if std::mem::take(&mut state.grew) {
            return Ok(());
        }
        state.held += 1;
        self.state.1.notify_all();
        state = self.state.1.wait_while(state, |state| state.holds).unwrap();
        state.held -= 1;
        let fails = state.fails;
        drop(state);
        if fails {
            return Err(Error::other("the disk failed"));
        }
        Ok(())
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.bytes.write(offset, data)
    }
}

#[test]
fn a_reader_goes_on_during_a_commit_and_sees_it_once_it_is_durable() {
    let chain = common::Chain::new(5);
    let id = chain.founding.header().chain();
    let (second, third) = (
        chain.after(&chain.founding, 1),
        chain.after(&chain.founding, 2),
    );
    let disk = Slow {
        bytes: common::Memory::of(Vec::new()),
        state: Arc::default(),
    };
    let mut journal = RedbJournal::open_backend(disk.clone(), Options::default()).unwrap();
    journal
        .commit(vec![chain.record(&chain.founding, Shelf::Accepted)])
        .unwrap();
    let reader = journal.reader().expect("redb has readers");
    disk.set(|state| state.holds = true);
    let record = chain.record(&second, Shelf::Accepted);
    let commits = std::thread::spawn(move || {
        let committed = journal.commit(vec![record]);
        (journal, committed)
    });
    disk.until_held();
    let (told, tops) = mpsc::channel();
    let reads = std::thread::spawn(move || {
        told.send(reader.top(&id)).unwrap();
        reader
    });
    let during = tops.recv_timeout(LIMIT).expect("a read waited");
    assert_eq!(during, Ok(Some(Sequence::FIRST)));
    let reader = reads.join().unwrap();
    disk.set(|state| state.holds = false);
    let (mut journal, committed) = commits.join().unwrap();
    assert_eq!(committed, Ok(()));
    assert_eq!(reader.top(&id).unwrap().map(Sequence::get), Some(2));

    disk.set(|state| state.fails = true);
    let failed = journal.commit(vec![chain.record(&third, Shelf::Accepted)]);
    assert!(failed.is_err());
    assert!(reader.top(&id).is_err(), "it answers after a failed commit");
}

/// A reader has the order from memory that it shares with the handle that
/// writes, so nothing but the rule below keeps a commit that the disk holds
/// up out of what it reads.
#[test]
fn a_reader_has_the_position_of_an_entry_once_its_commit_is_durable_and_not_before() {
    let chain = common::Chain::new(6);
    let id = chain.founding.header().chain();
    let second = chain.after(&chain.founding, 1);
    let disk = Slow {
        bytes: common::Memory::of(Vec::new()),
        state: Arc::default(),
    };
    let journal = RedbJournal::open_backend(disk.clone(), Options::default()).unwrap();
    let mut journal = Ordered::new(journal);
    journal.start().unwrap();
    journal
        .commit(vec![chain.record(&chain.founding, Shelf::Accepted)])
        .unwrap();
    let reader = journal.reader().expect("redb has readers");
    let two = Position::new(2).unwrap();
    let number = Sequence::new(2).unwrap();
    disk.set(|state| state.holds = true);
    let record = chain.record(&second, Shelf::Accepted);
    let commits = std::thread::spawn(move || {
        let committed = journal.commit(vec![record]);
        (journal, committed)
    });
    disk.until_held();
    let (told, found) = mpsc::channel();
    let reads = std::thread::spawn(move || {
        let has = |position| reader.at_position(position).map(|record| record.is_some());
        let during = (
            reader.end(),
            has(Position::FIRST),
            has(two),
            reader.position_at(&id, number),
        );
        told.send(during).unwrap();
        reader
    });
    let during = found.recv_timeout(LIMIT).expect("a read waited");
    assert_eq!(
        during,
        (Ok(Some(Position::FIRST)), Ok(true), Ok(false), Ok(None))
    );
    let reader = reads.join().unwrap();
    disk.set(|state| state.holds = false);
    let (_journal, committed) = commits.join().unwrap();
    assert_eq!(committed, Ok(()));
    assert_eq!(reader.end(), Ok(Some(two)));
    assert_eq!(reader.position_at(&id, number), Ok(Some(two)));
    let stored = reader.at_position(two).unwrap().expect("the entry");
    assert_eq!(stored.header().id(), second.header().id());
}
