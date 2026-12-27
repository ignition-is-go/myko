use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
};

use myko_entry::{ChainId, Delivery, EntryId, Sequence, Starts};

use crate::{Journal, JournalError, Note, NoteEdit, Record, Shelf};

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
    /// The commit that fails, after how many that work.
    failing: Cell<Option<(u32, Failure)>>,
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
    pub fn fail_next(&self, failure: Option<Failure>) -> Option<Failure> {
        self.fail_after(0, failure)
    }

    /// As [`MemoryJournal::fail_next`], after `works` commits that work.
    pub fn fail_after(&self, works: u32, failure: Option<Failure>) -> Option<Failure> {
        self.failing
            .replace(failure.map(|failure| (works, failure)))
            .map(|(_, failure)| failure)
    }

    /// Whether the commit that is asked for now fails.
    fn fails(&self) -> Option<Failure> {
        let (works, failure) = self.failing.take()?;
        let Some(left) = works.checked_sub(1) else {
            return Some(failure);
        };
        self.failing.set(Some((left, failure)));
        None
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

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        let failure = self.fails();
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
        for edit in notes {
            match edit {
                NoteEdit::Keep(Note { name, value }) => self.notes.insert(name, value),
                NoteEdit::Remove(name) => self.notes.remove(&name),
            };
        }
        if failure == Some(Failure::Everything) {
            return failed();
        }
        Ok(())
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

    #[test]
    fn the_memory_journal_keeps_the_order_of_its_entries() -> Result<(), String> {
        crate::order_conformance(MemoryJournal::new, |journal| journal)
    }
}
