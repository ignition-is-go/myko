//! What one node sends another that follows a walk.

pub use myko_items::walk::{Follow, Walk};
use serde::{Deserialize, Serialize};

use crate::{
    EntityStore, EventId, LogPosition, NodeError, NodeId, PrincipalId,
    entry::{Change, Entry, Subject},
};

/// Entries of a walk's members that the receiver may not hold yet.
///
/// Each group is the part of one command's commit that the source holds and
/// the walk reaches, so the receiver applies that part together. `through`
/// counts only once every group has been applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkBatch {
    pub source: NodeId,
    /// Where the source's journal ended when it read the walk, and the cursor
    /// to ask from next. `None` when the source has journaled nothing.
    pub through: Option<LogPosition>,
    pub groups: Vec<Vec<Entry>>,
}

impl WalkBatch {
    /// Returns the batch's entries, group after group.
    ///
    /// # Errors
    ///
    /// Returns an error when a group mixes commits or holds an entry whose
    /// identity is not a place in the commit it names.
    pub fn into_entries(self) -> Result<Vec<Entry>, NodeError> {
        for group in &self.groups {
            let commit = group.first().map(|entry| entry.group);
            if let Some(stray) = group
                .iter()
                .find(|entry| Some(entry.group) != commit || written_in(entry) != entry.group)
            {
                return Err(NodeError::InvalidReplicationBatch(format!(
                    "entry {:?} is not part of the commit its group names",
                    stray.id
                )));
            }
        }
        Ok(self.groups.into_iter().flatten().collect())
    }
}

/// Whether a node serves a walk to the caller asking for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalkAccess {
    /// The caller is sent nothing, exactly as if the walk's start did not
    /// exist.
    Denied,
    /// The caller may have what the walk reaches.
    Granted {
        /// Where this journal ended when access was last given. A cursor
        /// from before it was advanced while nothing was being sent, so it
        /// promises nothing and the whole walk is sent again.
        since: LogPosition,
    },
    /// The caller had access and it was taken back. It is sent what this
    /// node holds about `notice` since its cursor, which says so, and nothing
    /// the walk reaches.
    Withdrawn { notice: Subject },
}

/// What a slip or a grant lets its holder do with a thing.
///
/// A stand-in for the permission roles an owning principal lists: reading
/// only, or everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PermissionRole {
    /// Keep a copy and see it change. A node that may only view serves the
    /// thing to nobody, so what it changes in its copy stays on it.
    // NOTE(ts): the alias reads grants written when a grant said watch.
    #[serde(alias = "watch")]
    Viewer,
    /// Everything: change the thing, and serve it to whoever has a path to
    /// it, which is how changes reach the others.
    #[serde(alias = "change")]
    Full,
}

/// The slip a node presents with a request: its key, which the transport
/// proves, acts for `principal` within `role`.
///
/// Nothing signs a slip yet, so a receiver that holds no record of it takes
/// it on trust.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PresentedSlip {
    pub principal: PrincipalId,
    pub role: PermissionRole,
}

/// What a calling node says about itself, and why it calls, with a walk it
/// asks for.
///
/// Nothing signs it, so the node called keeps it as a claim and shows it as
/// one. It decides nothing a [`WalkGate`] decides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Introduction {
    /// How to reach the caller, as its transport writes a peer reference.
    pub reference: String,
    /// What the caller calls itself, and the machine it runs on.
    pub name: String,
    pub hostname: Option<String>,
    /// What the principal the caller acts for is called, when it acts for one.
    pub principal_name: Option<String>,
    pub says: Says,
}

/// Why a node introduces itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Says {
    /// It acts for nobody and asks the node it calls to vouch for it.
    AsksToJoin,
    /// It wrote the node it calls a slip for the principal its own slip
    /// names, at `at` in its journal, and waits for that node to ask for it.
    Vouched { at: LogPosition },
}

/// Who asks for a walk.
#[derive(Debug, Clone, Copy)]
pub struct WalkCaller<'a> {
    /// The calling node, as the transport authenticated it.
    pub node: &'a PrincipalId,
    pub slip: Option<&'a PresentedSlip>,
    pub introduction: Option<&'a Introduction>,
}

/// Decides, from what a node holds, whether it serves a walk to a caller.
///
/// It is asked while the node's state is held, at every export, so a decision
/// and the batch it shapes are read from the same journal end.
pub trait WalkGate: Send + Sync + 'static {
    fn access(&self, caller: WalkCaller<'_>, walk: &Walk, held: &EntityStore) -> WalkAccess;
}

/// One transport frame of a [`WalkBatch`].
///
/// A batch is cut between groups, never inside one. The receiver holds each
/// part as it arrives and moves its cursor only at the part that ends the
/// batch, because the cursor is true only of a batch applied whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkBatchPart {
    pub source: NodeId,
    pub groups: Vec<Vec<Entry>>,
    pub rest: WalkBatchRest,
}

/// What follows a part of a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WalkBatchRest {
    /// More parts of the same batch follow.
    More,
    /// The batch is complete, and `through` is the cursor to ask from next.
    Done { through: Option<LogPosition> },
}

impl WalkBatch {
    /// Cuts the batch into parts of about `budget` bytes of values each, a
    /// group that is larger than the budget travelling alone.
    #[must_use]
    pub fn into_parts(self, budget: usize) -> Vec<WalkBatchPart> {
        let source = self.source;
        let mut parts = Vec::new();
        let mut groups = Vec::new();
        let mut held = 0_usize;
        for group in self.groups {
            let size = group.iter().map(carried_bytes).sum::<usize>();
            if !groups.is_empty() && held.saturating_add(size) > budget {
                parts.push(WalkBatchPart {
                    source,
                    groups: std::mem::take(&mut groups),
                    rest: WalkBatchRest::More,
                });
                held = 0;
            }
            held = held.saturating_add(size);
            groups.push(group);
        }
        parts.push(WalkBatchPart {
            source,
            groups,
            rest: WalkBatchRest::Done {
                through: self.through,
            },
        });
        parts
    }
}

impl WalkBatchPart {
    /// Returns the part's groups as a batch that moves no cursor.
    #[must_use]
    pub fn into_batch(self) -> WalkBatch {
        WalkBatch {
            source: self.source,
            through: None,
            groups: self.groups,
        }
    }
}

/// What an entry weighs on the wire, near enough to cut a batch by: its value
/// and an allowance for its header.
fn carried_bytes(entry: &Entry) -> usize {
    const HEADER_ALLOWANCE: usize = 256;
    match &entry.change {
        Change::Set { payload } => payload.as_bytes().len().saturating_add(HEADER_ALLOWANCE),
        Change::Removed => HEADER_ALLOWANCE,
    }
}

const fn written_in(entry: &Entry) -> EventId {
    EventId::new(entry.id.node, entry.id.sequence)
}
