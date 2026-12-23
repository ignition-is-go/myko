//! What a node answers when it is handed an entry.

use myko_entry::{
    ChainHead, ChainId, EntryId, ListChangeRefused, MajorityRefused, Malformed, PrincipalId,
    PublicKey, Root, RuleSet, Sequence, Unsound,
};
use myko_journal::Shelf;

/// A part of the model this build does not have. Each is one unit of work.
///
/// Delete a variant when its unit lands. The compiler then points at every
/// place that still waited for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Missing {
    #[error("walks: the serving gate, replication by walk, and widening")]
    Walks,
    #[error("merge: state by field from the entries each change had seen, and collisions")]
    Merge,
    #[error("strict commit: gathering votes between nodes, and one line of versions per record")]
    StrictCommit,
    #[error("node list change: applying a change, and walking through list versions")]
    ListChange,
    #[error("recovery: ranked recovery keys and the undo window")]
    Recovery,
    #[error(
        "key replacement: the start check, a new key under the same node id, and the removal that closes a fork"
    )]
    KeyReplacement,
    #[error("work: offers, and the claim and its result as one strict record")]
    Work,
    #[error("leases: the two statements of a lease, and its generation")]
    Leases,
    #[error("transient entries: lifetimes, time remaining, and the newest by start count")]
    Transient,
    #[error("levels: type versions per root, migration, and held nodes")]
    Levels,
    #[error("sessions: session statements, their list of rights, and fresh proofs")]
    Sessions,
    #[error("keyless clients: a client with no key behind a node that signs for it")]
    KeylessClients,
    #[error("checkpoints: a cut across the chains of a thing, trimming, and links to a cut")]
    Checkpoints,
}

/// What a quarantined entry waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Awaiting {
    /// The entry before it in its chain. That entry is lost, not withheld: a
    /// withheld entry still arrives as a header.
    Predecessor { chain: ChainId, number: Sequence },
    /// The founding of the root it sits under, or of that root's owner.
    Founding(Root),
    /// A build that applies this rule set.
    Rules(RuleSet),
    /// A build that reads this kind of content.
    Reader(String),
    /// The statement the entry names, held with its content and accepted.
    Statement(EntryId),
    /// A grant, under the entry's root, that lets this principal make the
    /// change. The entry is made for a principal that does not own the root.
    Grant(PrincipalId),
    /// The entries after it in its chain, up to this number, which a removal
    /// names as the last accepted. Until they arrive this node cannot tell
    /// whether the entry is on the branch the removal accepts.
    Successor { chain: ChainId, number: Sequence },
}

/// Why the statement an entry names did not allow it at its point in its
/// chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lapse {
    /// The statement expired, and no trusted receipt from before the expiry
    /// covers the entry.
    Expired { statement: EntryId },
    /// The statement was removed, and the entry is past the last entry the
    /// removal names for its chain. A receipt plays no part.
    Removed {
        statement: EntryId,
        removal: EntryId,
    },
}

/// Two entries with one number in one chain. It freezes the key. It says
/// nothing about why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fork {
    pub key: PublicKey,
    pub chain: ChainId,
    pub number: Sequence,
}

/// Why an entry is not kept at all.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("malformed: {0}")]
    Malformed(Malformed),
    #[error("{0}")]
    Unsound(Unsound),
    #[error("the first entry of {0} is not held, so its key is not known")]
    UnknownChain(ChainId),
    #[error("the link names an entry that is not the one before it in its chain")]
    BrokenLink,
    #[error("the writer is not on the node list it names, or not under this key")]
    NotDesignated,
    #[error("the signer is not a receipt signer of the root's owner")]
    NotAReceiptSigner,
    #[error("the strict entry does not prove a majority: {0}")]
    NoMajority(MajorityRefused),
    #[error("the change of the node list was not agreed: {0}")]
    ListChange(ListChangeRefused),
    /// A later version of the record has committed, so a change decided at
    /// this one acts on a view that is gone.
    #[error("a later version of the record has committed")]
    StaleRecordVersion,
    /// A claim or lease with a higher generation has committed.
    #[error("a claim with a higher generation has committed")]
    StaleGeneration,
    #[error("the writer acts beyond the grant it names")]
    OutsideGrant,
    #[error(
        "the entry it names is not a statement of the kind this entry rests on, under this root"
    )]
    NotAStatement,
    #[error("the statement names another node or another principal")]
    NotTheStatedActor,
    #[error("the signer is not a designated node of the principal the statement speaks for")]
    NotTheirStatement,
    #[error("the node lent is not a designated node of the lender")]
    NotTheirNode,
    #[error("the statement does not sit under a root of the principal it names")]
    Misplaced,
    /// The change needs a fresh proof made on a designated node's page, bound
    /// to this change, and carries none that is.
    #[error("no fresh proof made on a designated node's page names the change")]
    NoFreshProof,
    #[error("the session's list of rights does not cover the entry")]
    OutsideSessionRights,
    #[error("the entry claims a session it was not signed by")]
    NotTheSessionKey,
    /// The node named to act for a principal has not accepted.
    #[error("the borrower has not accepted the lending")]
    NoAcceptance,
    /// A void signed after the undo window closed, as a receipt signer on the
    /// earlier list judged it.
    #[error("the undo window closed before the void was signed")]
    WindowClosed,
    /// A void signed by a recovery key ranked at or below the key that
    /// signed the recovery it voids.
    #[error("the void is not signed by a higher recovery key")]
    NotOutranked,
    /// The key handed over to a new key and writes nothing more.
    #[error("the key was handed over to a new key")]
    KeyHandedOver,
    /// A second entry at a number that a checkpoint already holds.
    #[error("the entry forks a chain before a checkpoint")]
    BeforeCheckpoint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every check passed. The entry is held as accepted.
    Accepted,
    /// The header continues its chain. This node does not hold the content.
    Withheld,
    /// Already held, with nothing new in this delivery.
    Duplicate,
    /// Quarantined until its evidence arrives. Never displayed.
    Pending(Awaiting),
    /// Quarantined because this build cannot judge it. A transient entry
    /// answers `Unjudged(Missing::Transient)` and is not kept: it is never
    /// journaled, and the unit that holds it in memory is not built.
    Unjudged(Missing),
    /// Kept for the owner. Its key is frozen, and receipts from a majority of
    /// the owner's voters do not cover it.
    Held,
    /// Kept for the owner, as `Held`. This entry shares its number with
    /// another.
    Forked(Fork),
    /// Kept for the owner, and not shown. The statement it names did not
    /// allow it at its point in its chain.
    NotInForce(Lapse),
    Refused(Refusal),
}

impl Verdict {
    /// Where an entry with this verdict is kept. `None` when it is not kept.
    pub(crate) const fn shelf(&self) -> Option<Shelf> {
        match self {
            Self::Accepted | Self::Withheld => Some(Shelf::Accepted),
            Self::Unjudged(Missing::Transient) | Self::Duplicate | Self::Refused(_) => None,
            Self::Pending(_) | Self::Unjudged(_) => Some(Shelf::Quarantined),
            Self::Held | Self::Forked(_) | Self::NotInForce(_) => Some(Shelf::Held),
        }
    }
}

/// What a node says about the newest entry of a chain it holds a copy of.
///
/// There is no way to get the copy without its standing, so a copy that ends
/// early is never shown as current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadReading {
    /// The node holds nothing of the chain that it may show. This is never an
    /// empty answer.
    Unknown,
    Current(ChainHead),
    /// A receipt from one of the owner's receipt signers names a later head
    /// than this copy reaches. Entries are missing.
    Behind {
        copy: ChainHead,
        known: ChainHead,
    },
    Forked(Fork),
}

/// How another node's head of a chain compares with this node's copy. Heads
/// are compared by entry id, because equal numbers do not show a fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    Same,
    TheyAreAhead,
    WeAreAhead,
    /// Their head is not in this node's copy at its number.
    Diverged,
    Unknown,
}
