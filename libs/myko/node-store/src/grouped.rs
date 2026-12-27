//! Group commit: a journal that holds commits in memory until it is flushed.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ops::Deref,
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use myko_entry::{ChainHead, ChainId, EntryId, Sequence, Starts};
use myko_journal::{
    Journal, JournalError, MemoryJournal, Note, NoteEdit, Ordered, Position, Record,
};

/// A journal over `J` whose commits wait for [`Grouped::flush`].
///
/// A node commits once for each entry it writes. Under this journal those
/// commits gather in memory, where every read sees them, and one flush makes
/// them durable as one batch. So nothing a node wrote is durable until the
/// flush returns, and a crash before it loses the whole group and no part.
///
/// The flush also gives each entry its [`Position`]: the journal keeps the
/// order in which it stored them, across every chain it holds.
pub struct Grouped<J> {
    /// `None` while a journal that failed is closed and did not open again.
    /// It is shared with the readers of [`Grouped::stored`].
    inner: Arc<Mutex<Option<Ordered<J>>>>,
    /// The journal's own reader, when it has one. A commit holds `inner` for
    /// as long as the disk takes, and those readers must not wait for it.
    reader: Arc<Mutex<Option<Ordered<J>>>>,
    waiting: RefCell<Waiting>,
    /// The position of each record that waits, as far as somebody asked.
    staged: RefCell<Staged>,
    /// What was handed over since [`Grouped::take_fresh`] was last called.
    /// `None` until it is.
    fresh: RefCell<Option<Vec<Record>>>,
    /// Records on the disk that [`Grouped::flush_records`] has not returned.
    untold: RefCell<Vec<(Position, Record)>>,
    /// How many records may wait before a commit flushes them by itself.
    spill: Cell<Option<usize>>,
    reopen: Option<RefCell<Reopen<J>>>,
}

/// Opens the journal again after it failed. The failed one is dropped first.
pub type Reopen<J> = Box<dyn FnMut() -> Result<J, JournalError> + Send>;

/// What is on the disk of a [`Grouped`] journal, for a reader on any thread.
/// It never sees a record that waits.
pub struct Stored<J> {
    inner: Arc<Mutex<Option<Ordered<J>>>>,
    reader: Arc<Mutex<Option<Ordered<J>>>>,
}

impl<J: Journal> Stored<J> {
    /// The record at `position`. `None` when the disk holds none there.
    pub fn at(&self, position: Position) -> Result<Option<Record>, JournalError> {
        self.read(|journal| journal.at_position(position))
    }

    /// A first record of `chain`, which says what the chain sits under. A
    /// chain is of one key under one root, so when it has several first
    /// entries, each of them says the same.
    pub fn first_of(&self, chain: &ChainId) -> Result<Option<Record>, JournalError> {
        let records = self.read(|journal| journal.at(chain, Sequence::FIRST))?;
        Ok(records.into_iter().next())
    }

    /// The position of the record that was stored first at a place.
    pub fn position_at(
        &self,
        chain: &ChainId,
        number: Sequence,
    ) -> Result<Option<Position>, JournalError> {
        self.read(|journal| journal.position_at(chain, number))
    }

    fn read<T>(
        &self,
        call: impl FnOnce(&Ordered<J>) -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        if let Some(reader) = lock(&self.reader).as_ref() {
            return call(reader);
        }
        lock(&self.inner)
            .as_ref()
            .map_or_else(|| Err(closed()), call)
    }

    /// Lets go of the journal, so its file is free.
    pub fn close(&self) {
        drop(lock(&self.reader).take());
        drop(lock(&self.inner).take());
    }
}

#[cfg(test)]
impl<J> Stored<J> {
    /// Keeps the journal in use, as a call that hangs in the disk does.
    #[allow(clippy::type_complexity, reason = "the two locks, for a test")]
    pub fn hold(
        &self,
    ) -> (
        MutexGuard<'_, Option<Ordered<J>>>,
        MutexGuard<'_, Option<Ordered<J>>>,
    ) {
        (lock(&self.reader), lock(&self.inner))
    }
}

fn lock<J>(inner: &Mutex<Option<J>>) -> MutexGuard<'_, Option<J>> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

fn closed() -> JournalError {
    JournalError("it is closed after a failure and has not opened again".to_owned())
}

/// The positions of the first `count` records that wait.
#[derive(Default)]
struct Staged {
    count: usize,
    at: HashMap<EntryId, Position>,
}

#[derive(Default)]
struct Waiting {
    /// What the next flush commits, in the order it was written.
    batch: Vec<Record>,
    /// The same records, indexed for reads.
    index: MemoryJournal,
}

impl<J: Journal> Grouped<J> {
    pub fn new(inner: J) -> Self {
        let inner = Ordered::new(inner);
        Self {
            reader: Arc::new(Mutex::new(inner.reader())),
            inner: Arc::new(Mutex::new(Some(inner))),
            waiting: RefCell::default(),
            staged: RefCell::default(),
            fresh: RefCell::default(),
            untold: RefCell::default(),
            spill: Cell::new(None),
            reopen: None,
        }
    }

    /// As [`Self::new`], with a way to open the journal again. redb refuses
    /// every call after one failed read or write until its file is reopened.
    pub fn reopening(inner: J, reopen: Reopen<J>) -> Self {
        Self {
            reopen: Some(RefCell::new(reopen)),
            ..Self::new(inner)
        }
    }

    /// Closes the journal and opens it again, when there is a way to. What
    /// waits keeps waiting. `newest` is an entry the journal must hold: one
    /// without it is not the journal that failed, and is not used.
    ///
    /// # Errors
    ///
    /// Returns why it did not open. Every read and flush fails until a later
    /// call opens it.
    pub fn reopen(&self, newest: Option<&EntryId>) -> Result<(), JournalError> {
        let Some(reopen) = &self.reopen else {
            return Ok(());
        };
        // Dropped first, because the open journal holds its own lock.
        drop(lock(&self.reader).take());
        drop(lock(&self.inner).take());
        let journal = (reopen.borrow_mut())()?;
        if let Some(newest) = newest
            && journal.entry(newest)?.is_none()
        {
            return Err(JournalError(format!(
                "the journal opened again without the entry {newest}, which it held"
            )));
        }
        // The order is read again from what the disk holds. An entry that
        // waits gets the position it had, which is the next one.
        let mut journal = Ordered::new(journal);
        journal.load()?;
        *lock(&self.reader) = journal.reader();
        *lock(&self.inner) = Some(journal);
        self.staged.replace(Staged::default());
        Ok(())
    }

    /// Makes a commit flush by itself once `count` records wait, for a caller
    /// that writes many entries in one call to the node. `None` ends it.
    pub(crate) fn spill_at(&self, count: Option<usize>) {
        self.spill.set(count);
    }

    /// How many records wait for a flush.
    pub fn waiting(&self) -> usize {
        self.waiting.borrow().batch.len()
    }

    /// The place of the newest record that waits for a flush. It is not on
    /// the disk, so it is for this crate alone.
    pub(crate) fn newest(&self) -> Option<ChainHead> {
        self.waiting.borrow().batch.last()?.header().head()
    }

    /// The position of the last entry on the disk.
    pub(crate) fn end(&self) -> Result<Option<Position>, JournalError> {
        self.read(Ordered::end)
    }

    /// The position that the next entry gets which is written now. Those
    /// that wait have theirs before it.
    pub(crate) fn next_position(&self) -> Result<Position, JournalError> {
        self.stage()?;
        self.read(Ordered::next)
    }

    /// Gives each record that waits its position. One that has it is not
    /// looked at again.
    fn stage(&self) -> Result<(), JournalError> {
        let waiting = self.waiting.borrow();
        let mut staged = self.staged.borrow_mut();
        let more = waiting.batch.get(staged.count..).unwrap_or_default();
        // A journal that has not read its order yet does so here.
        let positions = self.written(|journal| journal.stage(more))?;
        staged.count = waiting.batch.len();
        let ids = more.iter().map(|record| record.header().id());
        staged.at.extend(ids.zip(positions));
        drop((staged, waiting));
        Ok(())
    }

    /// The position of the entry that came first to a place, on the disk or
    /// waiting.
    pub(crate) fn position_at(
        &self,
        chain: &ChainId,
        number: Sequence,
    ) -> Result<Option<Position>, JournalError> {
        self.stage()?;
        let found = self.waiting.borrow().index.at(chain, number)?;
        let staged = self.staged.borrow();
        let waits = found
            .iter()
            .filter_map(|record| staged.at.get(&record.header().id()).copied());
        let stored = self.read(|journal| journal.position_at(chain, number))?;
        Ok(waits.chain(stored).min())
    }

    /// The position of the entry `id`, on the disk or waiting.
    pub(crate) fn position_of(
        &self,
        chain: &ChainId,
        number: Sequence,
        id: &EntryId,
    ) -> Result<Option<Position>, JournalError> {
        self.stage()?;
        if let Some(at) = self.staged.borrow().at.get(id) {
            return Ok(Some(*at));
        }
        self.read(|journal| journal.position_of(chain, number, id))
    }

    /// The records that were handed over since the last call, also those that
    /// came once more on another shelf. The first call begins to keep them, and
    /// gives none.
    pub(crate) fn take_fresh(&self) -> Vec<Record> {
        self.fresh.replace(Some(Vec::new())).unwrap_or_default()
    }

    /// Runs `call` on the handle that writes.
    fn written<T>(
        &self,
        call: impl FnOnce(&mut Ordered<J>) -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        lock(&self.inner)
            .as_mut()
            .map_or_else(|| Err(closed()), call)
    }

    fn read<T>(
        &self,
        call: impl FnOnce(&Ordered<J>) -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        lock(&self.inner)
            .as_ref()
            .map_or_else(|| Err(closed()), call)
    }

    /// Commits everything that waits as one batch, and returns how many
    /// records that was. Nothing is committed when nothing waits.
    ///
    /// # Errors
    ///
    /// Returns the journal's error. The records keep waiting, so a later
    /// flush tries them again.
    pub fn flush(&self) -> Result<usize, JournalError> {
        self.flush_records(Vec::new()).map(|records| records.len())
    }

    /// As [`Self::flush`], with `notes` in the same commit, and returns every
    /// record that reached the disk since the last call, each with its
    /// position. A note takes what waits to the disk with it, so some of them
    /// can have been there before this.
    pub(crate) fn flush_records(
        &self,
        notes: Vec<NoteEdit>,
    ) -> Result<Vec<(Position, Record)>, JournalError> {
        self.flush_noted(notes)?;
        Ok(std::mem::take(&mut *self.untold.borrow_mut()))
    }

    /// Stores `notes`, and all that waits with them.
    pub(crate) fn note(&self, notes: Vec<NoteEdit>) -> Result<(), JournalError> {
        self.flush_noted(notes)
    }

    fn flush_noted(&self, notes: Vec<NoteEdit>) -> Result<(), JournalError> {
        let batch = self.waiting.borrow().batch.clone();
        if batch.is_empty() && notes.is_empty() {
            return Ok(());
        }
        let mut inner = lock(&self.inner);
        let journal = inner.as_mut().ok_or_else(closed)?;
        let places = journal.stage(&batch)?;
        journal.commit_noted(batch, notes)?;
        drop(inner);
        let stored = std::mem::take(&mut *self.waiting.borrow_mut()).batch;
        self.staged.replace(Staged::default());
        self.untold
            .borrow_mut()
            .extend(places.into_iter().zip(stored));
        Ok(())
    }

    /// What is on the disk, for a reader on any thread.
    pub(crate) fn stored(&self) -> Stored<J> {
        Stored {
            inner: Arc::clone(&self.inner),
            reader: Arc::clone(&self.reader),
        }
    }

    fn count_start(&self) -> Result<Starts, JournalError> {
        lock(&self.inner).as_mut().ok_or_else(closed)?.start()
    }

    /// Notes are not grouped. A voter's answer leaves once its note is stored,
    /// and a note may speak of entries that wait, so all of it goes to the
    /// disk in one commit.
    ///
    /// A note that failed does not wait. The node that wrote it is stopped and
    /// its answer never left.
    fn take_in(&self, batch: Vec<Record>, notes: Vec<NoteEdit>) -> Result<(), JournalError> {
        let mut waiting = self.waiting.borrow_mut();
        waiting.index.commit(batch.clone())?;
        if let Some(fresh) = &mut *self.fresh.borrow_mut() {
            fresh.extend(batch.iter().cloned());
        }
        waiting.batch.extend(batch);
        let count = waiting.batch.len();
        drop(waiting);
        if !notes.is_empty() || self.spill.get().is_some_and(|full| count >= full) {
            self.flush_noted(notes)?;
        }
        Ok(())
    }
}

/// One [`Grouped`] journal that a node holds and its owner keeps hold of.
///
/// A node whose journal failed is stopped for good, and a new one is opened on
/// the same journal. The entries that wait are signed and on no disk, so they
/// must outlive both the stopped node and a new one that does not open.
pub struct Shared<J>(Rc<Grouped<J>>);

impl<J> Shared<J> {
    pub fn new(journal: Grouped<J>) -> Self {
        Self(Rc::new(journal))
    }
}

impl<J> Clone for Shared<J> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<J> Deref for Shared<J> {
    type Target = Grouped<J>;

    fn deref(&self) -> &Grouped<J> {
        &self.0
    }
}

impl<J: Journal> Journal for Shared<J> {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.0.count_start()
    }

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        self.0.take_in(batch, notes)
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.0.notes()
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.0.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.0.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.0.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.0.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.0.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.0.set_aside()
    }
}

impl<J: Journal> Journal for Grouped<J> {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.count_start()
    }

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        self.take_in(batch, notes)
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.read(Ordered::notes)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        let waiting = self.waiting.borrow().index.entry(id)?;
        waiting.map_or_else(
            || self.read(|inner| inner.entry(id)),
            |record| Ok(Some(record)),
        )
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        let waiting = self.waiting.borrow();
        let mut records = waiting.index.at(chain, number)?;
        for record in self.read(|inner| inner.at(chain, number))? {
            if waiting.index.entry(&record.header().id())?.is_none() {
                records.push(record);
            }
        }
        records.sort_by_key(|record| record.header().id());
        Ok(records)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        let waiting = self.waiting.borrow().index.top(chain)?;
        Ok(waiting.max(self.read(|inner| inner.top(chain))?))
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        let mut chains = self.read(Ordered::chains)?;
        chains.extend(self.waiting.borrow().index.chains()?);
        chains.sort();
        chains.dedup();
        Ok(chains)
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        let mut forks = self.read(Ordered::forks)?;
        let places: Vec<_> = self
            .waiting
            .borrow()
            .batch
            .iter()
            .map(|record| (record.header().chain(), record.number()))
            .collect();
        for (chain, number) in places {
            if self.at(&chain, number)?.len() > 1 {
                forks.push((chain, number));
            }
        }
        forks.sort();
        forks.dedup();
        Ok(forks)
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        let waiting = self.waiting.borrow();
        let mut aside = waiting.index.set_aside()?;
        for record in self.read(Ordered::set_aside)? {
            if waiting.index.entry(&record.header().id())?.is_none() {
                aside.push(record);
            }
        }
        aside.sort_by_key(|record| record.header().id());
        Ok(aside)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use myko_journal::{Journal as _, MemoryJournal, Note, NoteEdit};
    use myko_journal_redb::{Options, RedbJournal};

    use super::Grouped;
    use crate::NodeStore;

    /// The history index takes what a flush returns. A note stores the entries
    /// that wait before that flush, and the index must not miss them.
    #[test]
    fn the_next_flush_returns_what_a_note_took_to_the_disk() {
        let folder = crate::test_folder("note-untold").unwrap();
        NodeStore::open(&folder).unwrap().close().unwrap();
        let disk = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
        let chain = *disk.chains().unwrap().first().unwrap();
        let record = disk
            .at(&chain, myko_entry::Sequence::FIRST)
            .unwrap()
            .remove(0);

        let mut journal = Grouped::new(MemoryJournal::default());
        journal.commit(vec![record.clone()]).unwrap();
        let note = Note {
            name: b"key".to_vec(),
            value: b"value".to_vec(),
        };
        journal
            .commit_noted(Vec::new(), vec![NoteEdit::Keep(note)])
            .unwrap();
        assert_eq!(journal.waiting(), 0);
        let first = myko_journal::Position::FIRST;
        assert_eq!(
            journal.flush_records(Vec::new()).unwrap(),
            [(first, record)]
        );
        assert_eq!(journal.flush_records(Vec::new()).unwrap(), []);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
