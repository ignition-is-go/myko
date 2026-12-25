use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
};

use myko_entry::{ChainId, Delivery, EntryId, Sequence, Starts};

use crate::{Journal, JournalError, Note, Record, Shelf};

/// A journal that lives in memory.
///
/// A clone is a copy of the disk as it was, so a test can roll a node back or
/// run two copies of one node.
#[derive(Debug, Clone, Default)]
pub struct MemoryJournal {
    starts: u32,
    records: BTreeMap<EntryId, Record>,
    places: BTreeMap<(ChainId, Sequence), BTreeSet<EntryId>>,
    notes: BTreeMap<Vec<u8>, Vec<u8>>,
    failing: Cell<Option<Failure>>,
}

/// What a commit that returned an error left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Nothing is stored.
    Nothing,
    /// All of it is stored. The disk failed after that.
    Everything,
}

impl MemoryJournal {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the next commit fail, or takes that back. Answers what was set
    /// and has not happened. A test sees by it what a node does when a disk
    /// fails under it.
    pub const fn fail_next(&self, failure: Option<Failure>) -> Option<Failure> {
        self.failing.replace(failure)
    }

    /// Every record the journal stores, in entry id order. A test reads the
    /// whole of a node's disk by it. The [`Journal`] trait has no such
    /// read, since a node never needs one.
    pub fn records(&self) -> impl Iterator<Item = &Record> {
        self.records.values()
    }
}

impl Journal for MemoryJournal {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.starts = self
            .starts
            .checked_add(1)
            .ok_or_else(|| JournalError("the start count is used up".to_owned()))?;
        Ok(Starts(self.starts))
    }

    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        let failure = self.failing.take();
        let failed = || Err(JournalError("the disk failed".to_owned()));
        if failure == Some(Failure::Nothing) {
            return failed();
        }
        for record in batch {
            let header = record.header();
            self.places
                .entry((header.chain(), record.number()))
                .or_default()
                .insert(header.id());
            let id = header.id();
            // A header alone never replaces the whole entry: the content
            // stays, and only the shelf changes.
            let record = match (self.records.remove(&id), record.delivery()) {
                (Some(kept), Delivery::Withheld(_))
                    if matches!(kept.delivery(), Delivery::Full(_)) =>
                {
                    Record::new(kept.durable().clone(), record.shelf)
                }
                _ => record,
            };
            self.records.insert(id, record);
        }
        self.notes
            .extend(notes.into_iter().map(|note| (note.name, note.value)));
        if failure == Some(Failure::Everything) {
            return failed();
        }
        Ok(())
    }

    fn note(&self, name: &[u8]) -> Result<Option<Vec<u8>>, JournalError> {
        Ok(self.notes.get(name).cloned())
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        Ok(self
            .notes
            .iter()
            .map(|(name, value)| Note {
                name: name.clone(),
                value: value.clone(),
            })
            .collect())
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        Ok(self.records.get(id).cloned())
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        Ok(self
            .places
            .get(&(*chain, number))
            .into_iter()
            .flatten()
            .filter_map(|id| self.records.get(id).cloned())
            .collect())
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        Ok(self
            .places
            .range((*chain, Sequence::FIRST)..)
            .take_while(|((found, _), _)| found == chain)
            .map(|((_, number), _)| *number)
            .last())
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        let chains: BTreeSet<_> = self.places.keys().map(|(chain, _)| *chain).collect();
        Ok(chains.into_iter().collect())
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        Ok(self
            .places
            .iter()
            .filter(|(_, entries)| entries.len() > 1)
            .map(|(place, _)| *place)
            .collect())
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        Ok(self
            .records
            .values()
            .filter(|record| record.shelf != Shelf::Accepted)
            .cloned()
            .collect())
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_journal_keeps_the_journal_contract() -> Result<(), String> {
        crate::conformance(MemoryJournal::new, |journal| journal)
    }
}
