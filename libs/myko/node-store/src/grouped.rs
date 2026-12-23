//! Group commit: a journal that holds commits in memory until it is flushed.

use std::cell::RefCell;

use myko_entry::{ChainId, EntryId, Sequence, Starts};
use myko_journal::{Journal, JournalError, MemoryJournal, Record};

/// A journal over `J` whose commits wait for [`Grouped::flush`].
///
/// A node commits once for each entry it writes. Under this journal those
/// commits gather in memory, where every read sees them, and one flush makes
/// them durable as one batch. So nothing a node wrote is durable until the
/// flush returns, and a crash before it loses the whole group and no part.
pub struct Grouped<J> {
    inner: RefCell<J>,
    waiting: RefCell<Waiting>,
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
        Self {
            inner: RefCell::new(inner),
            waiting: RefCell::default(),
        }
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
        if batch.is_empty() {
            return Ok(0);
        }
        let count = batch.len();
        self.inner.borrow_mut().commit(batch)?;
        *self.waiting.borrow_mut() = Waiting::default();
        Ok(count)
    }
}

impl<J: Journal> Journal for Grouped<J> {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.get_mut().start()
    }

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        let waiting = self.waiting.get_mut();
        waiting.index.commit(batch.clone())?;
        waiting.batch.extend(batch);
        Ok(())
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        let waiting = self.waiting.borrow().index.entry(id)?;
        waiting.map_or_else(|| self.inner.borrow().entry(id), |record| Ok(Some(record)))
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        let waiting = self.waiting.borrow();
        let mut records = waiting.index.at(chain, number)?;
        for record in self.inner.borrow().at(chain, number)? {
            if waiting.index.entry(&record.header().id())?.is_none() {
                records.push(record);
            }
        }
        records.sort_by_key(|record| record.header().id());
        Ok(records)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        let waiting = self.waiting.borrow().index.top(chain)?;
        Ok(waiting.max(self.inner.borrow().top(chain)?))
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        let mut chains = self.inner.borrow().chains()?;
        chains.extend(self.waiting.borrow().index.chains()?);
        chains.sort();
        chains.dedup();
        Ok(chains)
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        let mut forks = self.inner.borrow().forks()?;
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
        for record in self.inner.borrow().set_aside()? {
            if waiting.index.entry(&record.header().id())?.is_none() {
                aside.push(record);
            }
        }
        aside.sort_by_key(|record| record.header().id());
        Ok(aside)
    }
}
