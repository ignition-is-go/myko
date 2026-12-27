//! A voter's answer rests on its note, and a note may speak of entries that
//! wait in memory. So under group commit a note is stored at once, in one
//! commit with every entry that waits.
#![allow(clippy::unwrap_used, clippy::panic_in_result_fn)]

mod common;

use std::{cell::RefCell, rc::Rc};

use myko_entry::{ChainId, EntryId, Sequence, Starts};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, NoteEdit, Record};
use myko_journal_redb::{Options, RedbJournal};
use myko_node_store::{Grouped, NodeStore};

/// What reached the disk, and whether the next commit fails.
#[derive(Default)]
struct Seen {
    /// How many entries and notes each commit held.
    commits: Vec<(usize, usize)>,
    fails: bool,
}

/// A disk that says what each commit held.
struct Watched {
    disk: MemoryJournal,
    seen: Rc<RefCell<Seen>>,
}

impl Journal for Watched {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.disk.start()
    }
    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        let mut seen = self.seen.borrow_mut();
        if seen.fails {
            return Err(JournalError("the disk failed".to_owned()));
        }
        seen.commits.push((batch.len(), notes.len()));
        self.disk.commit_noted(batch, notes)
    }
    fn notes(&self) -> Result<Vec<Note>, JournalError> {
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
fn a_note_is_stored_at_once_with_every_entry_that_waits() {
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
    let note = Note {
        name: b"key".to_vec(),
        value: b"value".to_vec(),
    };
    journal.commit(vec![record]).unwrap();
    assert!(seen.borrow().commits.is_empty(), "an entry alone waits");
    seen.borrow_mut().fails = true;
    assert!(
        journal
            .commit_noted(Vec::new(), vec![note.clone().into()])
            .is_err()
    );
    assert_eq!(journal.notes(), Ok(Vec::new()));
    assert_eq!(journal.waiting(), 1, "the entry still waits");
    seen.borrow_mut().fails = false;
    journal
        .commit_noted(Vec::new(), vec![note.clone().into()])
        .unwrap();
    // The entry, with the note and the note of where the entry is in the
    // order of the journal.
    assert_eq!(seen.borrow().commits, [(1, 2)]);
    assert_eq!(journal.notes(), Ok(vec![note]));
    assert_eq!(journal.waiting(), 0);
    std::fs::remove_dir_all(&folder).unwrap();
}
