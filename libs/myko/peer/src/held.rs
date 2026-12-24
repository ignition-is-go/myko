//! A journal that tells the hub what was stored, holds writes back until the
//! hub flushes them together, and refuses everything after a failure.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use myko_entry::{ChainId, Delivery, EntryId, Sequence, Starts};
use myko_journal::{Journal, JournalError, Note, Noted, Record};

enum Write {
    Commit(Vec<Record>),
    Shed(Vec<Record>),
    Note(Vec<Note>),
}

/// What was stored since the hub last looked.
#[derive(Debug, Default)]
pub struct Stored {
    pub chains: BTreeSet<ChainId>,
    pub notes: bool,
}

struct Core<J> {
    journal: J,
    failed: Option<JournalError>,
    /// Whether writes wait for [`Held::flush`].
    holding: bool,
    waiting: Vec<Write>,
    /// The newest form of each entry in `waiting`.
    over: BTreeMap<EntryId, Record>,
    stored: Stored,
}

impl<J: Journal> Core<J> {
    fn running(&self) -> Result<(), JournalError> {
        self.failed.clone().map_or(Ok(()), Err)
    }

    /// Runs one call of the journal. After the first failure there is no
    /// other: a commit that failed may be stored all the same, and only a
    /// new start can tell.
    fn guard<T>(
        &mut self,
        call: impl FnOnce(&mut J) -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        self.running()?;
        let result = call(&mut self.journal);
        if let Err(error) = &result {
            self.failed = Some(error.clone());
        }
        result
    }

    fn write(&mut self, write: Write) -> Result<(), JournalError> {
        self.running()?;
        match &write {
            Write::Commit(batch) | Write::Shed(batch) => self
                .stored
                .chains
                .extend(batch.iter().map(|record| record.header().chain())),
            Write::Note(_) => self.stored.notes = true,
        }
        if !self.holding {
            return self.store(write);
        }
        match write {
            Write::Commit(batch) => {
                let batch: Vec<_> = batch
                    .into_iter()
                    .map(|record| match self.over.get(&record.header().id()) {
                        Some(older) => after(older, record),
                        None => record,
                    })
                    .collect();
                self.cover(&batch);
                if let Some(Write::Commit(last)) = self.waiting.last_mut() {
                    last.extend(batch);
                } else {
                    self.waiting.push(Write::Commit(batch));
                }
            }
            Write::Shed(batch) => {
                self.cover(&batch);
                self.waiting.push(Write::Shed(batch));
            }
            Write::Note(notes) => {
                if let Some(Write::Note(last)) = self.waiting.last_mut() {
                    last.extend(notes);
                } else {
                    self.waiting.push(Write::Note(notes));
                }
            }
        }
        Ok(())
    }

    fn cover(&mut self, batch: &[Record]) {
        self.over.extend(
            batch
                .iter()
                .map(|record| (record.header().id(), record.clone())),
        );
    }

    fn store(&mut self, write: Write) -> Result<(), JournalError> {
        self.guard(|journal| match write {
            // NOTE(ts): one record for an entry in one commit, the newest.
            Write::Commit(batch) => journal.commit(newest(batch)),
            Write::Shed(batch) => journal.shed(batch),
            Write::Note(notes) => {
                let notes: BTreeMap<_, _> = notes.into_iter().collect();
                journal.note(notes.into_iter().collect())
            }
        })
    }

    /// Stores what waits, in the order it was written. What a node that
    /// stops in between has stored is what it had at some moment.
    fn flush(&mut self) -> Result<(), JournalError> {
        self.over.clear();
        for write in std::mem::take(&mut self.waiting) {
            self.store(write)?;
        }
        self.running()
    }
}

/// `record` in place of `older`. As in every journal, a header alone never
/// replaces the whole entry.
fn after(older: &Record, record: Record) -> Record {
    if matches!(older.delivery(), Delivery::Full(_))
        && matches!(record.delivery(), Delivery::Withheld(_))
    {
        Record::new(older.durable().clone(), record.shelf)
    } else {
        record
    }
}

fn newest(batch: Vec<Record>) -> Vec<Record> {
    let mut places: BTreeMap<EntryId, usize> = BTreeMap::new();
    let mut kept: Vec<Record> = Vec::new();
    for record in batch {
        let id = record.header().id();
        if let Some(older) = places.get(&id).and_then(|place| kept.get_mut(*place)) {
            *older = after(older, record);
        } else {
            places.insert(id, kept.len());
            kept.push(record);
        }
    }
    kept
}

/// The journal a [`crate::Hub`] opens its node on.
pub struct Held<J>(Rc<RefCell<Core<J>>>);

impl<J: Journal> Held<J> {
    /// Two handles on one journal: one for the node and one for the hub.
    pub(crate) fn pair(journal: J) -> (Self, Self) {
        let core = Rc::new(RefCell::new(Core {
            journal,
            failed: None,
            holding: false,
            waiting: Vec::new(),
            over: BTreeMap::new(),
            stored: Stored::default(),
        }));
        (Self(Rc::clone(&core)), Self(core))
    }

    /// From now on writes wait for [`Held::flush`].
    pub(crate) fn hold(&self) {
        self.0.borrow_mut().holding = true;
    }

    /// Stores what waits. From now on a write is stored at once.
    pub(crate) fn flush(&self) -> Result<(), JournalError> {
        let mut core = self.0.borrow_mut();
        core.holding = false;
        core.flush()
    }

    pub(crate) fn failed(&self) -> Option<JournalError> {
        self.0.borrow().failed.clone()
    }

    pub(crate) fn take_stored(&self) -> Stored {
        std::mem::take(&mut self.0.borrow_mut().stored)
    }

    /// The journal itself, when this is the last handle on it.
    pub(crate) fn into_inner(self) -> Option<J> {
        Rc::into_inner(self.0).map(|core| core.into_inner().journal)
    }

    /// Reads past what waits.
    fn read<T>(&self, call: impl FnOnce(&J) -> Result<T, JournalError>) -> Result<T, JournalError> {
        let mut core = self.0.borrow_mut();
        core.flush()?;
        core.guard(|journal| call(journal))
    }
}

impl<J: Journal> Journal for Held<J> {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.0.borrow_mut().guard(Journal::start)
    }

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.0.borrow_mut().write(Write::Commit(batch))
    }

    fn shed(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.0.borrow_mut().write(Write::Shed(batch))
    }

    fn note(&mut self, notes: Vec<Note>) -> Result<(), JournalError> {
        self.0.borrow_mut().write(Write::Note(notes))
    }

    fn notes(&self) -> Result<Vec<Noted>, JournalError> {
        self.read(Journal::notes)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        let mut core = self.0.borrow_mut();
        core.running()?;
        if let Some(record) = core.over.get(id) {
            return Ok(Some(record.clone()));
        }
        core.guard(|journal| journal.entry(id))
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.read(|journal| journal.at(chain, number))
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.read(|journal| journal.top(chain))
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.read(Journal::chains)
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.read(Journal::forks)
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.read(Journal::set_aside)
    }
}
