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
mod order;

pub use conformance::{conformance, order_conformance};
pub use memory::{Failure, MemoryJournal};
use myko_entry::{ChainId, Delivery, Durable, EntryId, Sequence, SignedHeader, Starts};
pub use order::{OWNER_NOTE, Ordered, Placed, Position, is_order_note};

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

    /// The record with its header alone.
    #[must_use]
    pub fn withhold(self) -> Self {
        Self {
            durable: self.durable.withhold(),
            ..self
        }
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

/// A small value a node keeps under a name and writes over, such as what it
/// promised as a voter, or how far it copied a root. The journal does not
/// read either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

/// What a commit does to one note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteEdit {
    /// Stores the note over the one with its name.
    Keep(Note),
    /// Removes the note with this name, if there is one.
    Remove(Vec<u8>),
}

impl From<Note> for NoteEdit {
    fn from(note: Note) -> Self {
        Self::Keep(note)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the journal failed: {0}")]
pub struct JournalError(pub String);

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
    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.commit_noted(batch, Vec::new())
    }

    /// Stores `batch` as [`Journal::commit`] does, and makes the edits to the
    /// notes in their order: all of it, or none.
    ///
    /// This is the one way to write a note. A note can speak of entries, those
    /// of `batch` and any committed before. So a journal that holds entries
    /// back stores them in the same step, and no note is ever on the disk
    /// without an entry that it speaks of.
    ///
    /// # Errors
    ///
    /// Returns an error unless all of it is durable.
    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError>;

    /// A second handle on this journal for a thread that only reads. It sees
    /// each commit once that is durable, and a commit under way does not hold
    /// it up. `None` when a read has to wait for the commit.
    fn reader(&self) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }

    /// Every stored note, ordered by name. A node reads them when it opens.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    fn notes(&self) -> Result<Vec<Note>, JournalError>;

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
