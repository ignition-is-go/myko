//! Group commit: a journal that holds commits in memory until it is flushed.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ops::Deref,
    rc::Rc,
};

use myko_entry::{ChainHead, ChainId, EntryId, Sequence, Starts};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Record};

/// A journal over `J` whose commits wait for [`Grouped::flush`].
///
/// A node commits once for each entry it writes. Under this journal those
/// commits gather in memory, where every read sees them, and one flush makes
/// them durable as one batch. So nothing a node wrote is durable until the
/// flush returns, and a crash before it loses the whole group and no part.
pub struct Grouped<J> {
    /// `None` while a journal that failed is closed and did not open again.
    inner: RefCell<Option<J>>,
    waiting: RefCell<Waiting>,
    /// How many records may wait before a commit flushes them by itself.
    spill: Cell<Option<usize>>,
    reopen: Option<RefCell<Reopen<J>>>,
}

/// Opens the journal again after it failed. The failed one is dropped first.
pub type Reopen<J> = Box<dyn FnMut() -> Result<J, JournalError> + Send>;

fn closed() -> JournalError {
    JournalError("it is closed after a failure and has not opened again".to_owned())
}

#[derive(Default)]
struct Waiting {
    /// What the next flush commits, in the order it was written.
    batch: Vec<Record>,
    /// The same records, indexed for reads.
    index: MemoryJournal,
    /// The newest note of each name that the next flush commits.
    notes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

impl<J: Journal> Grouped<J> {
    pub fn new(inner: J) -> Self {
        Self {
            inner: RefCell::new(Some(inner)),
            waiting: RefCell::default(),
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
        drop(self.inner.borrow_mut().take());
        let journal = (reopen.borrow_mut())()?;
        if let Some(newest) = newest
            && journal.entry(newest)?.is_none()
        {
            return Err(JournalError(format!(
                "the journal opened again without the entry {newest}, which it held"
            )));
        }
        *self.inner.borrow_mut() = Some(journal);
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

    fn read<T>(&self, call: impl FnOnce(&J) -> Result<T, JournalError>) -> Result<T, JournalError> {
        self.inner
            .borrow()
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
        let batch = self.waiting.borrow().batch.clone();
        let notes = self.waiting.borrow().notes.clone();
        if batch.is_empty() && notes.is_empty() {
            return Ok(0);
        }
        let count = batch.len();
        self.inner
            .borrow_mut()
            .as_mut()
            .ok_or_else(closed)?
            .commit_noted(
                batch,
                notes
                    .into_iter()
                    .map(|(name, value)| Note { name, value })
                    .collect(),
            )?;
        *self.waiting.borrow_mut() = Waiting::default();
        Ok(count)
    }

    fn keeps(&self) -> bool {
        self.inner.borrow().as_ref().is_some_and(J::keeps_notes)
    }

    fn all_notes(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, JournalError> {
        let mut notes: BTreeMap<_, _> = self.read(J::notes)?.into_iter().collect();
        for (name, value) in &self.waiting.borrow().notes {
            match value {
                Some(value) => notes.insert(name.clone(), value.clone()),
                None => notes.remove(name),
            };
        }
        Ok(notes.into_iter().collect())
    }

    fn all_of(&self, ids: &[EntryId]) -> Result<Vec<Record>, JournalError> {
        let waiting = self.waiting.borrow();
        let mut found = waiting.index.entries(ids)?;
        let rest: Vec<EntryId> = if found.is_empty() {
            ids.to_vec()
        } else {
            let held = |id: &&EntryId| !matches!(waiting.index.entry(id), Ok(Some(_)));
            ids.iter().filter(held).copied().collect()
        };
        found.extend(self.read(|inner| inner.entries(&rest))?);
        Ok(found)
    }

    fn count_start(&self) -> Result<Starts, JournalError> {
        self.inner.borrow_mut().as_mut().ok_or_else(closed)?.start()
    }

    fn take_in(&self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        let mut waiting = self.waiting.borrow_mut();
        waiting.index.commit(batch.clone())?;
        waiting.batch.extend(batch);
        waiting
            .notes
            .extend(notes.into_iter().map(|note| (note.name, note.value)));
        let count = waiting.batch.len();
        drop(waiting);
        if self.spill.get().is_some_and(|full| count >= full) {
            self.flush()?;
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

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.0.take_in(batch, Vec::new())
    }

    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        self.0.take_in(batch, notes)
    }

    fn keeps_notes(&self) -> bool {
        self.0.keeps()
    }

    fn notes(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, JournalError> {
        self.0.all_notes()
    }

    fn entries(&self, ids: &[EntryId]) -> Result<Vec<Record>, JournalError> {
        self.0.all_of(ids)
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

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.take_in(batch, Vec::new())
    }

    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        self.take_in(batch, notes)
    }

    fn keeps_notes(&self) -> bool {
        self.keeps()
    }

    fn notes(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, JournalError> {
        self.all_notes()
    }

    fn entries(&self, ids: &[EntryId]) -> Result<Vec<Record>, JournalError> {
        self.all_of(ids)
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
        let mut chains = self.read(J::chains)?;
        chains.extend(self.waiting.borrow().index.chains()?);
        chains.sort();
        chains.dedup();
        Ok(chains)
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        let mut forks = self.read(J::forks)?;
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
        for record in self.read(J::set_aside)? {
            if waiting.index.entry(&record.header().id())?.is_none() {
                aside.push(record);
            }
        }
        aside.sort_by_key(|record| record.header().id());
        Ok(aside)
    }
}
