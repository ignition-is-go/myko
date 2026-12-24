//! What a node answers when it is handed an entry.

use myko_entry::{
    ChainHead, ChainId, EntryId, ListChangeRefused, MajorityRefused, Malformed, NodeId,
    PrincipalId, PublicKey, Root, RuleSet, Sequence, Unsound,
};
use myko_sign_in::token::BadToken;

/// A part of the model this build does not have. Each is one unit of work.
///
/// Delete a variant when its unit lands. The compiler then points at every
/// place that still waited for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Missing {
    #[error("walks: the serving gate, replication by walk, and widening")]
    Walks,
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
    /// A grant, under the root, that covers a change this node was asked to
    /// write for this principal. An entry names its grant, so this is never
    /// said of one.
    Grant(PrincipalId),
    /// The content of an entry the node holds as a header alone. It may be
    /// the acceptance a lent write needs, and the node cannot tell.
    Content(EntryId),
    /// A voter of the owner that accepts the proof in this entry. The proof
    /// is made for it. Whether it is fresh is for a voter to say.
    ProofAcceptance(EntryId),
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
    /// The key of the session signed two entries with one number, under this
    /// root or another, and no receipt of a voter of the owner covers the
    /// entry.
    KeyForked { session: EntryId },
    /// The statement was removed, and the entry is not the entry the removal
    /// names for its chain nor one that entry links back to. No
    /// receipt says that somebody who may not cut finished work came late. Of
    /// a session it is any statement the session rests on, or
    /// another one of the same terms.
    Removed {
        statement: EntryId,
        removal: EntryId,
    },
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
    /// The rest are said by a voter that is asked to accept a proof.
    #[error("the person was last asked too long ago, or ahead of this node's clock")]
    StaleProof,
    #[error("the session of the proof does not hold now")]
    SessionOver,
    #[error(
        "the page, the login or the provider's keys of the proof were withdrawn or are set aside"
    )]
    SignInWithdrawn { statement: EntryId },
    #[error("the entry carries no proof to accept")]
    NothingToAccept,
    #[error(
        "the token says more than a sign-in needs: turn off {claim} for the page at the provider"
    )]
    UnexpectedClaim { claim: String },
    /// The token in a session is not a sign-in of the account it names, on
    /// the page it names, for these terms.
    #[error("the person did not sign in for the session: {0}")]
    NotSignedIn(BadToken),
    #[error("the session lasts longer after the sign-in than its page allows")]
    SessionTooLong,
    #[error("the session's list of rights does not cover the entry")]
    OutsideSessionRights,
    #[error("the entry claims a session it was not signed by")]
    NotTheSessionKey,
    #[error("the entry is made for a principal that does not own the root, and names no grant")]
    NamesNoGrant,
    /// The one refusal that an arrival can lift. The entry is kept and waits
    /// for the borrower's half.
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
