//! One change to one entity or edge, as it is journaled and copied.

pub use myko_items::entry::{Change, EdgeRef, EntityRef, Payload, Subject, TypeName};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{EventId, LogPosition, NodeId, PermissionRole, PrincipalId};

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
    /// Whom the writer acted for. Nothing signs it yet, so it is what the
    /// writer said, and no holder checks it.
    #[serde(default, skip_serializing_if = "MadeFor::is_unrecorded")]
    pub made_for: MadeFor,
    pub subject: Subject,
    pub change: Change,
}

/// Whom a change was made for: the principal the writing node acted for when
/// the command committed, read once for the command's whole group.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MadeFor {
    /// The node carried a standing slip. Shared, so every entry of a group
    /// points at one record and an entry stays small.
    Principal(Arc<ActingSlip>),
    /// The node carried no slip.
    Nobody,
    /// Written by a build that did not record whom a change was made for.
    #[default]
    Unrecorded,
}

/// The principal a node's standing slip named, within its role.
///
/// The role is kept because the same principal's node may hold a slip that
/// only views, and a holder judging the change needs to know which it was.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActingSlip {
    pub principal: PrincipalId,
    pub role: PermissionRole,
}

impl MadeFor {
    #[must_use]
    pub fn principal(principal: PrincipalId, role: PermissionRole) -> Self {
        Self::Principal(Arc::new(ActingSlip { principal, role }))
    }

    #[must_use]
    pub const fn is_unrecorded(&self) -> bool {
        matches!(self, Self::Unrecorded)
    }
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
