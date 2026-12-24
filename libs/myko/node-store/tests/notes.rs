//! A note can say what the node holds. Under group commit the entries it
//! speaks of may still wait in memory, so they reach the disk first.
#![allow(clippy::unwrap_used, clippy::panic_in_result_fn)]

mod common;

use std::{cell::RefCell, rc::Rc};

use myko_entry::{ChainId, EntryId, Sequence, Starts};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Noted, Record};
use myko_journal_redb::{Options, RedbJournal};
use myko_node_store::{Grouped, NodeStore};
use myko_server::DurableStore as _;

/// What reached the disk, in order, and whether the next commit fails.
#[derive(Default)]
struct Seen {
    calls: Vec<&'static str>,
    fails: bool,
}

/// A disk that says in which order it was written.
struct Watched {
    disk: MemoryJournal,
    seen: Rc<RefCell<Seen>>,
}

impl Journal for Watched {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.disk.start()
    }
    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        if self.seen.borrow().fails {
            return Err(JournalError("the disk failed".to_owned()));
        }
        self.seen.borrow_mut().calls.push("entries");
        self.disk.commit(batch)
    }
    fn note(&mut self, notes: Vec<Note>) -> Result<(), JournalError> {
        self.seen.borrow_mut().calls.push("note");
        self.disk.note(notes)
    }
    fn notes(&self) -> Result<Vec<Noted>, JournalError> {
        self.disk.notes()
    }
    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.disk.entry(id)
    }
    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.disk.at(chain, number)
    }
    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.disk.top(chain)
    }
    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.disk.chains()
    }
    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.disk.forks()
    }
    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.disk.set_aside()
    }
}

#[test]
fn a_journal_that_groups_commits_keeps_the_journal_contract() -> Result<(), String> {
    myko_journal::conformance(
        || Grouped::new(MemoryJournal::default()),
        |journal| {
            journal.flush().unwrap();
            journal
        },
    )
}

#[test]
fn a_note_reaches_the_disk_after_every_entry_that_waits() {
    let folder = common::folder("note-order");
    let store = NodeStore::open(&folder).unwrap();
    store.close().unwrap();
    drop(store);
    let disk = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let chain = *disk.chains().unwrap().first().unwrap();
    let record = disk.at(&chain, Sequence::FIRST).unwrap().remove(0);

    let seen = Rc::new(RefCell::new(Seen::default()));
    let mut journal = Grouped::new(Watched {
        disk: MemoryJournal::default(),
        seen: Rc::clone(&seen),
    });
    let note: Note = (b"key".to_vec(), Some(b"value".to_vec()));
    journal.commit(vec![record]).unwrap();
    seen.borrow_mut().fails = true;
    assert!(journal.note(vec![note.clone()]).is_err());
    assert_eq!(journal.notes(), Ok(Vec::new()), "a note without its entry");
    assert_eq!(journal.waiting(), 1);
    seen.borrow_mut().fails = false;
    journal.note(vec![note]).unwrap();
    assert_eq!(seen.borrow().calls, ["entries", "note"]);
    assert_eq!(journal.waiting(), 0);
    std::fs::remove_dir_all(&folder).unwrap();
}
