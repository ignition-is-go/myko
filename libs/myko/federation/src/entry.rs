//! One change to one entity or edge, as it is journaled and copied.

pub use myko_items::entry::{Change, EdgeRef, EntityRef, Payload, Subject, TypeName};
use serde::{Deserialize, Serialize};

use crate::{EventId, LogPosition, NodeId};

/// Identity of an entry: the writer's event and the entry's place in it.
///
/// Ordered by node, then sequence, then index, which breaks ties between
/// entries of equal height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EntryId {
    pub node: NodeId,
    pub sequence: LogPosition,
    pub index: u32,
}

/// One entity or edge change.
///
/// Every field before `change` is the header a copying node reads. The value
/// is the [`Payload`] inside `change`, which a copying node passes on as it
/// arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: EntryId,
    /// The commit of the command that wrote this entry. A holder applies the
    /// entries of one group that it holds together.
    pub group: EventId,
    /// One more than the subject's height on the writer when written.
    pub height: u64,
    pub subject: Subject,
    pub change: Change,
}

impl Entry {
    /// The order that decides a subject's state: the greatest rank wins.
    #[must_use]
    pub const fn rank(&self) -> (u64, EntryId) {
        (self.height, self.id)
    }
}

/// A change a command made, before its commit gives it an identity.
///
/// The writer's journal keeps the draft. The commit event supplies the rest of
/// the [`Entry`]: its origin is the group, its origin and the draft's place in
/// the batch are the id, and the height follows from the writer's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryDraft {
    pub subject: Subject,
    pub change: Change,
}
