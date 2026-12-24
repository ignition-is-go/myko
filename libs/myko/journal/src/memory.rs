use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{ChainId, Delivery, EntryId, Sequence, Starts};

use crate::{Journal, JournalError, Note, Noted, Record, Shelf};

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
}

impl MemoryJournal {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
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
        Ok(())
    }

    fn shed(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        for record in &batch {
            self.records.remove(&record.header().id());
        }
        self.commit(batch.into_iter().map(Record::withhold).collect())
    }

    fn note(&mut self, notes: Vec<Note>) -> Result<(), JournalError> {
        for (key, value) in notes {
            match value {
                Some(value) => self.notes.insert(key, value),
                None => self.notes.remove(&key),
            };
        }
        Ok(())
    }

    fn notes(&self) -> Result<Vec<Noted>, JournalError> {
        Ok(self
            .notes
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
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
