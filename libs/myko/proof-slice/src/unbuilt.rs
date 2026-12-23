//! The verbs the cases need that this build cannot perform yet.
//!
//! Each line is a verb, what it will answer, and the unit of work that
//! builds it. A case that calls one fails with that unit as its error. To
//! turn a case green, build the unit, then move its verbs out of this table
//! and give them bodies in `mesh.rs`.

use myko_entry::{
    Ballot, ChainHead, ChainId, Entry, EntryId, FreshProof, KeylessId, Keypair, ListChange,
    ListProposal, ListVersion, NodeId, Outgoing, PrincipalId, PublicKey, RecordVersion, Roles,
    Root, Sequence, TypeName, Vote, WallTime,
};
use myko_journal::MemoryJournal;
use myko_node::{Draft, Fork, Missing, Verdict};

use crate::mesh::{Mesh, Who};

/// What a node shows for one field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// The node holds nothing it may show as current.
    Unknown,
    Absent,
    Value(Vec<u8>),
    /// Concurrent values, ordered by height and then entry id.
    Collision(Vec<Vec<u8>>),
}

/// An offered job, named by the entry that offered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub offer: EntryId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub job: EntryId,
    pub worker: NodeId,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectRun {
    Ran,
    AlreadyDone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResult {
    /// The effect may have run and no result stands.
    Unknown,
    /// No claim has run its effect.
    Open,
    Done(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelReading {
    At(u32),
    /// The root's level is above what this node reads. The node holds, and
    /// says so.
    Held {
        reads: u32,
        root: u32,
    },
}

/// Migrated values, written and not yet made current. The same migration
/// resumed after a crash has the same id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub id: EntryId,
    pub ty: TypeName,
    pub level: u32,
    /// The entries that carry the migrated values.
    pub values: Vec<Entry>,
}

/// A session: a throwaway key, and the statement that lists its rights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub key: PublicKey,
    pub statement: Entry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub id: KeylessId,
    pub behind: NodeId,
}

/// What an edge that holds a valid session tries. Each one changes authority
/// or identity, so it needs a fresh proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeAttempt {
    BindLogin,
    DelegateToSelf,
    ChangeGrant,
    ChangeRole,
    ChangeOwner,
}

/// Where a resumed walk starts: after this number of the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub chain: ChainId,
    pub after: Sequence,
}

/// What a strict commit came to. `entry` is the strict entry when a majority
/// agreed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub verdict: Verdict,
    pub entry: Option<Entry>,
}

/// The old key's statement, carried in the new key's first entry, that the
/// new key signs from now and the old key writes nothing more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handover {
    pub node: NodeId,
    pub old: PublicKey,
    pub new: PublicKey,
    /// The old key's last entry on each chain it wrote. The old key signs
    /// nothing past these. What it signed up to them stands, in whatever
    /// order it arrives.
    pub last: Vec<ChainHead>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replacement {
    pub key: PublicKey,
    pub handover: Handover,
}

/// What a node finds when it checks itself at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartCheck {
    /// A peer holds the node's own chain no further than its journal.
    Clean,
    /// A peer holds a later head of the node's own chain.
    PeerAhead(ChainHead),
    /// The second record of chain heads is ahead of the journal.
    RecordAhead(ChainHead),
    /// No peer in reach, and nothing outside the journal shows a rollback.
    Alone,
}

macro_rules! unbuilt {
    ($(
        $(#[$doc:meta])*
        $unit:ident: fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $answer:ty;
    )*) => {
        impl Mesh {
            $(
                $(#[$doc])*
                #[allow(
                    clippy::unused_self,
                    clippy::needless_pass_by_ref_mut,
                    clippy::missing_const_for_fn
                )]
                pub fn $name(&mut self, $($arg: $ty),*) -> Result<$answer, Missing> {
                    $(let _ = $arg;)*
                    Err(Missing::$unit)
                }
            )*
        }
    };
}

// NOTE(ts): where a verb's entry is stored. A verb that makes an entry on a
// node through that node's own checks stores it there, as `Node::write`,
// `Node::sign_receipt` and the foundings do. Handing it back to its maker
// answers `Duplicate`. A verb whose line says it signs without `by`'s own
// checks stores nothing on `by`, as `Mesh::forge` does, so `by` accepts it
// like any receiver. A verb signed by a key that is no node's (`recover`,
// `void`) stores it nowhere. Every case body follows this rule.
unbuilt! {
    /// `by`, for the root's owner, grants the principal of `to` the notes
    /// named by `scope`. A scope names one entity, not the ones under it.
    Statements: fn grant(by: Who, root: Root, to: Who, scope: &str) -> Entry;
    /// `by`, for the root's owner, grants `to` every entity of type `ty`.
    Statements: fn grant_type(by: Who, root: Root, to: PrincipalId, ty: &TypeName) -> Entry;
    /// A write by a node that is not designated, under a statement, signed
    /// without the writer's own checks.
    Statements: fn write_under(by: Who, evidence: &Entry, root: Root, draft: &Draft) -> Entry;
    /// As `write_under`, with the entry's time set by the writer.
    Statements: fn write_under_dated(by: Who, evidence: &Entry, root: Root, draft: &Draft, time: WallTime) -> Entry;
    /// A statement that `node` acts for the root's owner until `expires`.
    Statements: fn acts_for(by: Who, root: Root, node: Who, expires: WallTime) -> Entry;
    /// `by` removes `statement`. A write under it stands when it is no
    /// later in its chain than `last_accepted`, and not otherwise. A receipt
    /// decides nothing here.
    Statements: fn remove(by: Who, root: Root, statement: &Entry, last_accepted: &Entry) -> Entry;
    /// Whether `at` shows `entry`.
    Statements: fn visible(at: Who, root: Root, entry: &Entry) -> bool;
    /// The owner's half of lending `by` to `borrower`.
    Statements: fn lend(by: Who, borrower: PrincipalId) -> Entry;
    /// The borrower's half: `by`, a designated node of the borrower, accepts
    /// the owner's offer.
    Statements: fn accept_lending(by: Who, offer: &Entry) -> Entry;
    /// An entry `by` signs as made for `made_for`, naming `evidence`, without
    /// `by`'s own checks.
    Statements: fn act_for(by: Who, made_for: PrincipalId, evidence: &Entry, root: Root, draft: &Draft) -> Entry;

    /// `from` serves `chain` to `to`: content where `to` may read it, and
    /// the header alone where it may not.
    Walks: fn serve(from: Who, to: Who, chain: &ChainId) -> Vec<Verdict>;
    /// As `serve`, interrupted after `through`. The cursor says where to
    /// resume.
    Walks: fn serve_through(from: Who, to: Who, chain: &ChainId, through: Sequence) -> (Vec<Verdict>, Cursor);
    /// `from` serves `to` the rest of a walk from `cursor`.
    Walks: fn resume(from: Who, to: Who, cursor: &Cursor) -> Vec<Verdict>;
    /// How many times `at` swept for children that lost their parent.
    Walks: fn sweeps(at: Who) -> usize;

    Merge: fn shown(at: Who, root: Root, entity: &str, field: &str) -> Shown;
    /// A write that names what `by` had seen of the field.
    Merge: fn write_seen(by: Who, root: Root, draft: &Draft) -> Entry;

    /// `proposer` gathers votes from the nodes it can reach and writes the
    /// strict entry if a majority agreed. Each voter keeps its promise
    /// durably.
    StrictCommit: fn commit_strict(proposer: Who, root: Root, draft: &Draft, record: RecordVersion, reachable: &[Who]) -> Commit;
    /// `voter` votes, or declines because of an earlier promise or because
    /// the ballot names a list it has signed away from.
    StrictCommit: fn vote(voter: Who, ballot: &Ballot) -> Option<Vote>;

    /// The entry `by` signs for `change`, without `by`'s own checks.
    ListChange: fn change_nodes(by: Who, change: &ListChange) -> Entry;
    ListChange: fn list_version(at: Who, owner: PrincipalId) -> ListVersion;
    /// `voter`, an old voter, signs `proposal` with the votes it cast. From
    /// then on it signs nothing under the older list, before it has received
    /// any entry that carries the change.
    ListChange: fn sign_outgoing(voter: Who, proposal: &ListProposal) -> Outgoing;
    /// A new voter's signature on `proposal`, or `None` when it does not
    /// hold what the old signers voted for.
    ListChange: fn sign_incoming(voter: Who, proposal: &ListProposal, outgoing: &[Outgoing]) -> Option<Vote>;

    /// A recovery key of the owner's founding replaces the designated nodes.
    Recovery: fn recover(key: &Keypair, owner: PrincipalId, members: &[(Who, Roles)]) -> Entry;
    /// A higher recovery key voids a recovery.
    Recovery: fn void(key: &Keypair, recovery: &Entry) -> Entry;

    /// The owner's removal of a forked key. It names the last accepted entry
    /// of each branch, and the node that continues with the new key it took.
    KeyReplacement: fn remove_key(by: Who, fork: Fork, last_accepted: &[EntryId], successor: Who) -> Entry;
    /// `who` takes a new key and keeps its node id. Its next entry under each
    /// root is the new key's first, and it carries the handover.
    KeyReplacement: fn replace_key(who: Who) -> Replacement;
    /// The handover `at` read from the first entry of a new key.
    KeyReplacement: fn handover(at: Who, entry: &Entry) -> Option<Handover>;
    /// `who` becomes a new node, with a new key and an id of its own.
    KeyReplacement: fn become_new_node(who: Who) -> NodeId;
    /// `who` checks itself at start: against the second record of chain
    /// heads, then against `peers`.
    KeyReplacement: fn start_check(who: Who, peers: &[Who]) -> StartCheck;
    /// Stops a node and starts it on `disk`, as a restore of the journal file
    /// alone does. The second record of chain heads is not rolled back.
    KeyReplacement: fn restore_journal(who: Who, disk: MemoryJournal) -> ();

    Work: fn offer(by: Who, root: Root, name: &str) -> Job;
    Work: fn claim(worker: Who, job: &Job) -> Claim;
    /// `from` hands `to` the entries that carry `claim`, so `to` knows the
    /// claim and the record version it committed at.
    Work: fn hand_claim(from: Who, to: Who, claim: &Claim) -> ();
    /// The claim's effect at `destination`, which counts what reaches it.
    Work: fn effect(worker: Who, claim: &Claim, destination: &str) -> EffectRun;
    /// How many effects reached `destination`.
    Work: fn effects_at(destination: &str) -> usize;
    /// The verdict of the nodes that decide the job's record.
    Work: fn complete(worker: Who, claim: &Claim, result: &[u8]) -> Verdict;
    Work: fn result(at: Who, job: &Job) -> JobResult;
    Work: fn generation(at: Who, job: &Job) -> u64;

    Leases: fn lease(holder: Who, root: Root, resource: &str) -> Entry;
    Leases: fn take_over(holder: Who, root: Root, resource: &str) -> Entry;
    /// What `at` serves as the holder of the note's lease.
    Leases: fn served(at: Who, root: Root, entity: &str, field: &str) -> Shown;

    /// The transient status `at` shows for a note. `None` once it lapsed.
    Transient: fn status(at: Who, root: Root, entity: &str) -> Option<Vec<u8>>;

    /// Starts a node built to read `ty` up to level `reads`, knowing only
    /// the fields in `knows`.
    Levels: fn start_reading(name: &str, ty: &TypeName, reads: u32, knows: &[&str]) -> Who;
    /// One upgrade that raises every type in `types` to `level` together.
    Levels: fn raise_level(by: Who, root: Root, types: &[TypeName], level: u32) -> Entry;
    Levels: fn level(at: Who, root: Root, ty: &TypeName) -> LevelReading;
    /// A statement of a kind every node must read to keep serving.
    Levels: fn require_statement(by: Who, root: Root, kind: &str) -> Entry;
    Levels: fn serving(at: Who, root: Root) -> bool;
    /// Writes each value of `ty` as `upgrade` makes it, and stops before the
    /// level is published.
    Levels: fn migrate_values(by: Who, root: Root, ty: &TypeName, level: u32, upgrade: fn(&[u8]) -> Vec<u8>) -> Migration;
    Levels: fn resume_migration(by: Who, root: Root) -> Migration;
    Levels: fn publish_level(by: Who, migration: &Migration) -> Entry;

    /// A session for `person` held by `edge`, whose list of rights covers
    /// these roots and types.
    Sessions: fn session(edge: Who, person: PrincipalId, rights: &[(Root, TypeName)]) -> Session;
    Sessions: fn session_write(session: &Session, root: Root, draft: &Draft) -> Entry;
    /// An entry the edge signs with its own key in the session's name.
    Sessions: fn write_in_session_name(edge: Who, session: &Session, root: Root, draft: &Draft) -> Entry;
    /// A fresh proof from the session's person, made on `page`'s proof page,
    /// bound to `attempt`.
    Sessions: fn fresh_proof(page: Who, session: &Session, attempt: EdgeAttempt) -> FreshProof;
    /// The proof a silent sign-in obtains on `page`'s proof page, with no
    /// person present. It names no change.
    Sessions: fn silent_proof(page: Who, session: &Session) -> FreshProof;
    /// The entry for `attempt`, signed with the session key. It carries
    /// `proof` when one is given.
    Sessions: fn edge_attempt(session: &Session, attempt: EdgeAttempt, proof: Option<&FreshProof>) -> Entry;

    /// The voters in `voters` make a checkpoint of everything they hold
    /// under `root`.
    Checkpoints: fn checkpoint(by: Who, root: Root, voters: &[Who]) -> Entry;
    /// `at` drops what the checkpoint lets it drop. Answers how many entries
    /// it dropped.
    Checkpoints: fn trim(at: Who, checkpoint: &Entry) -> usize;
    /// Whether `at` keeps `entry` as evidence, apart from what it shows.
    Checkpoints: fn kept_as_evidence(at: Who, entry: &Entry) -> bool;

    KeylessClients: fn keyless_client(behind: Who, name: &str) -> Client;
    KeylessClients: fn client_write(client: &Client, root: Root, draft: &Draft) -> Entry;
    KeylessClients: fn client_reads(client: &Client, root: Root, entity: &str, field: &str) -> Shown;
}
