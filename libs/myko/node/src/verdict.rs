//! What a node answers when it is handed an entry.

use myko_entry::{
    ChainHead, ChainId, DecisionId, EntryId, MajorityRefused, Malformed, NodeId, PrincipalId,
    PublicKey, Root, RuleSet, Sequence, Unsound, WallTime,
};

/// A part of the model this build does not have. Each is one unit of work.
///
/// Delete a variant when its unit lands. The compiler then points at every
/// place that still waited for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Missing {
    #[error("walks: the serving gate, replication by walk, and widening")]
    Walks,
    #[error("recovery: decisions by a ranked recovery key, and which of two lines stands")]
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
    /// The decision that made the node list which the entry names.
    List(DecisionId),
    /// The decisions up to this change of the list, or the part of this decision
    /// for the root. The change ended the list that the entry rests on, or it
    /// removed the key that signed the entry. The node does not hold yet which
    /// came first.
    Decisions(DecisionId),
    /// A build that applies this rule set.
    Rules(RuleSet),
    /// A build that reads this kind of content, or this form of it.
    Reader(String),
    /// The statement the entry names, held with its content and accepted.
    Statement(EntryId),
    /// A grant, under the root, that covers a change this node was asked to
    /// write for this principal. An entry names its grant, so this is never
    /// said of one.
    Grant(PrincipalId),
    /// The content of an entry the node holds as a header alone. It may be
    /// the acceptance a lent write needs, and the node cannot tell.
    Content(EntryId),
    /// Something accepted that names the entry's signer, whose first key
    /// gives this node id: the owner's list, or a statement under the root.
    Naming(NodeId),
}

/// Why the statement an entry rests on did not allow it at its point in its
/// chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lapse {
    /// The statement ended, and no trusted receipt dated inside its span
    /// covers the entry.
    Expired { statement: EntryId },
    /// The statement has not started by this node's clock, and no trusted
    /// receipt dated inside its span covers the entry.
    NotYet { statement: EntryId },
    /// The statement sits at or past a fork of its own chain, and receipts
    /// from a majority of the owner's voters do not cover it.
    SetAside { statement: EntryId },
    /// The statement was removed, and the entry is not the entry the removal
    /// names for its chain nor one that entry links back to. A receipt plays
    /// no part.
    Removed {
        statement: EntryId,
        removal: EntryId,
    },
    /// A decision removed the key that signed the entry, and the entry is
    /// after the last ones that it leaves. This entry carries the decision.
    KeyRemoved { removal: EntryId },
}

/// Two entries with one number in one chain. It says nothing about why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fork {
    pub key: PublicKey,
    pub chain: ChainId,
    pub number: Sequence,
}

/// Why an entry is refused.
///
/// A node keeps no entry that it cannot place: one that is malformed or
/// unsound, one of an unknown chain, one with a broken link. An entry whose
/// content is refused keeps its place in its chain, as its header would, and
/// shows nothing.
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
    /// No list that is held here names the signer. A later list may.
    #[error("no node list of the root's owner names the signer")]
    NotOnAnyList,
    #[error("the signer is not a receipt signer of the root's owner")]
    NotAReceiptSigner,
    #[error("the strict entry does not prove a majority: {0}")]
    NoMajority(MajorityRefused),
    #[error("the level does not carry a majority that says it reads it: {0}")]
    NotReady(MajorityRefused),
    /// A majority of a list signed the decision, and the list was not in force
    /// there: it had ended, or the node held another change for the same list
    /// first.
    #[error("the list that decided it was not in force at its place")]
    OffTheLine,
    /// A later version of the record has committed, and another entry
    /// carried this one first.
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
    #[error("the entry is made for a principal that does not own the root, and names no grant")]
    NamesNoGrant,
    /// The entry is kept and waits for the borrower's half.
    #[error("the borrower has not accepted the lending")]
    NoAcceptance,
    /// The key handed over to a new key and writes nothing more.
    #[error("the key was handed over to a new key")]
    KeyHandedOver,
    /// A second entry at a number that a checkpoint already holds.
    #[error("the entry forks a chain before a checkpoint")]
    BeforeCheckpoint,
}

impl Refusal {
    /// Whether no arrival lifts it, as the permission rules give it.
    ///
    /// The refusals that no rule gives yet are not known to last, so they
    /// answer no. The unit that gives one says which it is.
    #[must_use]
    pub const fn is_for_good(&self) -> bool {
        match self {
            Self::Malformed(_)
            | Self::NotDesignated
            | Self::NotAReceiptSigner
            | Self::NoMajority(_)
            | Self::NotReady(_)
            | Self::OutsideGrant
            | Self::NotAStatement
            | Self::NotTheStatedActor
            | Self::Misplaced
            | Self::NamesNoGrant => true,
            // The first three are said by the lists that are held, and a later one
            // may name the key. The others are said before an entry has a place
            // in a chain, or not yet.
            Self::NotOnAnyList
            | Self::NotTheirStatement
            | Self::NotTheirNode
            | Self::NoAcceptance
            | Self::Unsound(_)
            | Self::OffTheLine
            | Self::UnknownChain(_)
            | Self::BrokenLink
            | Self::StaleRecordVersion
            | Self::StaleGeneration
            | Self::NoFreshProof
            | Self::OutsideSessionRights
            | Self::NotTheSessionKey
            | Self::KeyHandedOver
            | Self::BeforeCheckpoint => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every check passed. The entry is held as accepted.
    Accepted,
    /// The header continues its chain. This node does not hold the content,
    /// so it says nothing of what the entry may do.
    Withheld,
    /// Already held, with nothing new in this delivery. An entry that was
    /// answered as refused is answered again with how it stands.
    Duplicate,
    /// Quarantined until its evidence arrives. Never displayed.
    Pending(Awaiting),
    /// Quarantined because this build cannot judge it. A transient entry
    /// answers `Unjudged(Missing::Transient)` and is not kept: it is never
    /// journaled, and the unit that holds it in memory is not built.
    Unjudged(Missing),
    /// Kept for the owner. It sits past a fork of its chain, and receipts
    /// from a majority of the owner's voters do not cover it.
    Held,
    /// Kept for the owner, as `Held`. This entry shares its number with
    /// another.
    Forked(Fork),
    /// Kept for the owner, and not shown. The statement it rests on did not
    /// allow it at its point in its chain.
    NotInForce(Lapse),
    Refused(Refusal),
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

/// A chain that the receipts of a node do not cover to its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainStop {
    pub chain: ChainId,
    pub key: PublicKey,
    /// Whether something permitted names the key under the root. If not, no
    /// receipt lists the chain at all. The signer may be a stranger, or one
    /// whose statement or whose principal's founding is missing here.
    pub is_named: bool,
    /// The first entry that a receipt leaves out, and its number.
    pub entry: EntryId,
    pub number: Sequence,
    pub by: StoppedBy,
    /// Since when this node holds that entry and could not go on past it, by
    /// its clock. It is not stored. After a start it is the time of that start,
    /// and the stop may be older. [`Self::reached`] stands after a start.
    pub since: WallTime,
    /// The furthest head that receipts of this node name in the chain, and the
    /// date of the first that did. It is read from the journal, so a start
    /// does not change it. `None` when none names the chain.
    pub reached: Option<(ChainHead, WallTime)>,
}

/// What keeps a receipt from covering an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoppedBy {
    /// The node lacks this. When the entry rests on a statement that waits for
    /// something itself, it is what that statement waits for.
    Awaiting(Awaiting),
    /// The borrower has not accepted this lending.
    Acceptance(EntryId),
    /// A rule that is not built decides.
    Unjudged(Missing),
    /// The chain forks there. The entry is one of those with that number.
    Fork(Fork),
    /// A refusal that is not for good.
    Refused(Refusal),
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
