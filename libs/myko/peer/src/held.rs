//! A journal that tells the hub what was stored, holds writes back until the
//! hub flushes them together, and refuses everything after a failure.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use myko_entry::{ChainId, Delivery, EntryId, Root, Sequence, Starts};
use myko_journal::{Journal, JournalError, Note, NoteEdit, Record};
use myko_node::Learned;

/// What waits for the next flush. All of it goes to the disk in one commit,
/// so a note never is there without an entry that it speaks of.
#[derive(Default)]
struct Waiting {
    batch: Vec<Record>,
    /// The place of each entry in `batch`. There is one record of each, the
    /// newest.
    places: BTreeMap<EntryId, usize>,
    /// The last edit of each note.
    notes: BTreeMap<Vec<u8>, NoteEdit>,
}

impl Waiting {
    fn take_in(&mut self, batch: Vec<Record>, notes: Vec<NoteEdit>) {
        for record in batch {
            let id = record.header().id();
            let older = self.places.get(&id).copied();
            if let Some(older) = older.and_then(|place| self.batch.get_mut(place)) {
                *older = after(older, record);
            } else {
                self.places.insert(id, self.batch.len());
                self.batch.push(record);
            }
        }
        for edit in notes {
            self.notes.insert(name_of(&edit).to_vec(), edit);
        }
    }

    fn entry(&self, id: &EntryId) -> Option<&Record> {
        self.batch.get(*self.places.get(id)?)
    }

    fn is_empty(&self) -> bool {
        self.batch.is_empty() && self.notes.is_empty()
    }
}

fn name_of(edit: &NoteEdit) -> &[u8] {
    match edit {
        NoteEdit::Keep(Note { name, .. }) | NoteEdit::Remove(name) => name,
    }
}

/// What was stored since the hub last looked.
#[derive(Debug, Default)]
pub struct Stored {
    pub records: Vec<Record>,
    /// The roots of which this node wants something else now.
    pub wants: BTreeSet<Root>,
    /// The roots that it knows more of, though no entry need have come.
    pub knows: BTreeSet<Root>,
    /// The roots of which it left something out, or believes more.
    pub doubts: BTreeSet<Root>,
}

impl Stored {
    fn note(&mut self, notes: &[NoteEdit]) {
        for edit in notes {
            match Learned::of_note(name_of(edit)) {
                Some(Learned::Wants(root)) => self.wants.insert(root),
                Some(Learned::Knows(root)) => self.knows.insert(root),
                Some(Learned::Doubts(root)) => self.doubts.insert(root),
                None => false,
            };
        }
    }
}

struct Core<J> {
    journal: J,
    failed: Option<JournalError>,
    /// Whether writes wait for [`Held::flush`].
    holding: bool,
    /// Counts the writes that were held back.
    held: u64,
    waiting: Waiting,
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

    fn write(&mut self, batch: Vec<Record>, notes: Vec<NoteEdit>) -> Result<(), JournalError> {
        self.running()?;
        self.stored.records.extend(batch.iter().cloned());
        self.stored.note(&notes);
        if !self.holding {
            return self.guard(|journal| journal.commit_noted(batch, notes));
        }
        self.held = self.held.wrapping_add(1);
        self.waiting.take_in(batch, notes);
        Ok(())
    }

    /// Stores what waits.
    fn flush(&mut self) -> Result<(), JournalError> {
        let waiting = std::mem::take(&mut self.waiting);
        if !waiting.is_empty() {
            let notes = waiting.notes.into_values().collect();
            self.guard(|journal| journal.commit_noted(waiting.batch, notes))?;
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

/// The journal a [`crate::Hub`] opens its node on.
pub struct Held<J>(Rc<RefCell<Core<J>>>);

impl<J: Journal> Held<J> {
    /// Two handles on one journal: one for the node and one for the hub.
    pub(crate) fn pair(journal: J) -> (Self, Self) {
        let core = Rc::new(RefCell::new(Core {
            journal,
            failed: None,
            holding: false,
            held: 0,
            waiting: Waiting::default(),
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

    pub(crate) fn held(&self) -> u64 {
        self.0.borrow().held
    }

    pub(crate) fn failed(&self) -> Option<JournalError> {
        self.0.borrow().failed.clone()
    }

    pub(crate) fn take_stored(&self) -> Stored {
        std::mem::take(&mut self.0.borrow_mut().stored)
    }

    /// A handle on the journal below, for one that is shared by its clones.
    /// What waits for a flush here is not in it yet.
    #[must_use]
    pub fn below(&self) -> J
    where
        J: Clone,
    {
        self.0.borrow().journal.clone()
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

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        self.0.borrow_mut().write(batch, notes)
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.read(Journal::notes)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        let mut core = self.0.borrow_mut();
        core.running()?;
        if let Some(record) = core.waiting.entry(id) {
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

#[cfg(test)]
mod tests {
    use myko_journal::{Journal as _, JournalError, MemoryJournal, Note, NoteEdit};

    use super::Held;

    #[test]
    #[allow(clippy::panic_in_result_fn)]
    fn of_the_edits_of_a_note_that_wait_the_last_one_is_stored() -> Result<(), JournalError> {
        let keep = |name: &str, value: &str| {
            NoteEdit::Keep(Note {
                name: name.into(),
                value: value.into(),
            })
        };
        let (mut node, hub) = Held::pair(MemoryJournal::default());
        hub.hold();
        node.commit_noted(Vec::new(), vec![keep("a", "1"), keep("b", "1")])?;
        node.commit_noted(
            Vec::new(),
            vec![keep("a", "2"), NoteEdit::Remove(b"b".to_vec())],
        )?;
        hub.flush()?;
        let stored = node.notes()?;
        assert_eq!(stored.len(), 1);
        assert!(
            stored
                .iter()
                .all(|note| note.name == b"a" && note.value == b"2")
        );
        Ok(())
    }
}
