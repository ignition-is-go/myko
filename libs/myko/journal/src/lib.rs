//! The journal: where a node keeps the entries it holds.
//!
//! A journal stores and indexes. It judges nothing. The node decides which
//! shelf an entry goes on, and the journal makes that durable.
//!
//! Reads go by entry id and by place in a chain, so a node never has to load
//! its whole history to answer a question.

#![forbid(unsafe_code)]

mod conformance;
mod memory;

pub use conformance::conformance;
pub use memory::MemoryJournal;
use myko_entry::{ChainId, Delivery, Durable, EntryId, Sequence, SignedHeader, Starts};

/// Where a stored entry stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shelf {
    /// Passed every check the node ran.
    Accepted,
    /// Its evidence has not arrived. Never displayed, and drives no effect.
    Quarantined,
    /// Kept for the owner to accept or reject.
    Held,
}

/// One stored entry: whole, or its header alone when this node was refused
/// the content.
///
/// A record holds a [`Durable`], so only a verified, numbered delivery can be
/// stored. A transient entry is never a record. Neither is anything that did
/// not pass [`myko_entry::Unverified::verify`]:
///
/// ```compile_fail
/// # use myko_entry::Delivery;
/// # use myko_journal::{Record, Shelf};
/// fn store(delivery: Delivery) -> Record {
///     Record::new(delivery, Shelf::Accepted)
/// }
/// ```
///
/// ```
/// # use myko_entry::{Delivery, Placed, Unverified};
/// # use myko_journal::{Record, Shelf};
/// fn store(delivery: Delivery, key: &myko_entry::PublicKey) -> Option<Record> {
///     match Unverified::from(delivery).verify(key).ok()?.placed() {
///         Placed::Durable(durable) => Some(Record::new(durable, Shelf::Accepted)),
///         Placed::Transient(_) => None,
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    durable: Durable,
    pub shelf: Shelf,
}

impl Record {
    #[must_use]
    pub const fn new(durable: Durable, shelf: Shelf) -> Self {
        Self { durable, shelf }
    }

    #[must_use]
    pub const fn durable(&self) -> &Durable {
        &self.durable
    }

    #[must_use]
    pub const fn delivery(&self) -> &Delivery {
        self.durable.delivery()
    }

    #[must_use]
    pub const fn header(&self) -> &SignedHeader {
        self.durable.header()
    }

    #[must_use]
    pub const fn number(&self) -> Sequence {
        self.durable.number()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the journal failed: {0}")]
pub struct JournalError(pub String);

/// A note as the journal keeps it: its name and its value.
pub type Noted = (Vec<u8>, Vec<u8>);

/// Something a node asks its journal to keep beside the entries, so that its
/// next start need not read all of them. A journal never reads one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub name: Vec<u8>,
    /// `None` takes the note of this name away.
    pub value: Option<Vec<u8>>,
}

/// Durable storage for one node. Two processes never open one journal.
pub trait Journal {
    /// Counts one more start of the node, durably, and returns the count.
    ///
    /// # Errors
    ///
    /// Returns an error unless the new count is durable.
    fn start(&mut self) -> Result<Starts, JournalError>;

    /// Stores every record of `batch`, or none of them. A record whose entry
    /// is already stored replaces it, which is how content arrives for a
    /// withheld header and how an entry changes shelf.
    ///
    /// One call is one durable commit, so a caller that groups writes pays
    /// for one flush.
    ///
    /// # Errors
    ///
    /// Returns an error unless the whole batch is durable.
    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError>;

    /// Stores `batch` as [`Journal::commit`] does, and each note in place of
    /// the one with its name, all in one commit or none of it.
    ///
    /// A journal that keeps no notes stores the batch alone. A node then
    /// reads every entry when it opens.
    ///
    /// # Errors
    ///
    /// Returns an error unless the whole batch is durable.
    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        drop(notes);
        self.commit(batch)
    }

    /// Whether [`Journal::commit_noted`] stores notes.
    fn keeps_notes(&self) -> bool {
        false
    }

    /// Every note stored, ordered by name.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn notes(&self) -> Result<Vec<Noted>, JournalError> {
        Ok(Vec::new())
    }

    /// Each of `ids` that is stored, in the order given.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn entries(&self, ids: &[EntryId]) -> Result<Vec<Record>, JournalError> {
        ids.iter()
            .filter_map(|id| self.entry(id).transpose())
            .collect()
    }

    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError>;

    /// Every stored entry with this number in this chain, ordered by entry
    /// id. More than one is a fork.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError>;

    /// The highest number stored in this chain.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError>;

    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn chains(&self) -> Result<Vec<ChainId>, JournalError>;

    /// Every place that holds more than one entry.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError>;

    /// Every stored entry that is not on the accepted shelf, ordered by entry
    /// id. A node works to keep this short.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn set_aside(&self) -> Result<Vec<Record>, JournalError>;
}
