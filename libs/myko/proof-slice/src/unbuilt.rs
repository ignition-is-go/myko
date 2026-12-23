//! The verbs the cases need that this build cannot perform yet.
//!
//! Each line is a verb, what it will answer, and the unit of work that
//! builds it. A case that calls one fails with that unit as its error. To
//! turn a case green, build the unit, then move its verbs out of this table
//! and give them bodies in `mesh.rs`.

use myko_entry::{
    Ballot, ChainId, Entry, EntryId, ListChange, ListVersion, NodeId, PrincipalId, PublicKey,
    RecordVersion, Roles, Root, TypeName, Vote, WallTime,
};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectRun {
    Ran,
    AlreadyDone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResult {
    Unknown,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client(());

/// What an edge that holds a valid session tries without a fresh proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeAttempt {
    BindLogin,
    DelegateToSelf,
    ChangeGrant,
    ChangeRole,
    ChangeOwner,
    /// A proof obtained by a silent sign-in, attached to a change of a grant.
    SilentSignIn,
    /// A proof made on the edge's own copy of the proof page.
    OwnProofPage,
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

unbuilt! {
    /// `by`, for the root's owner, grants the principal of `to` the notes
    /// named by `scope`.
    Statements: fn grant(by: Who, root: Root, to: Who, scope: &str) -> Entry;
    /// A write by a node that is not designated, under a statement.
    Statements: fn write_under(by: Who, evidence: &Entry, root: Root, draft: &Draft) -> Entry;
    /// As `write_under`, with the entry's time set by the writer.
    Statements: fn write_under_dated(by: Who, evidence: &Entry, root: Root, draft: &Draft, time: WallTime) -> Entry;
    /// A statement that `node` acts for the root's owner until `expires`.
    Statements: fn acts_for(by: Who, root: Root, node: Who, expires: WallTime) -> Entry;
    Statements: fn remove(by: Who, root: Root, statement: &Entry) -> Entry;
    /// Whether `at` shows `entry`.
    Statements: fn visible(at: Who, root: Root, entry: &Entry) -> bool;
    /// The owner's half of lending `by` to `borrower`. The borrower's half
    /// is not written.
    Statements: fn lend(by: Who, borrower: PrincipalId) -> Entry;
    /// An entry `by` signs as made for `made_for`, naming `evidence`, without
    /// `by`'s own checks.
    Statements: fn act_for(by: Who, made_for: PrincipalId, evidence: &Entry, root: Root, draft: &Draft) -> Entry;

    /// `from` serves `chain` to `to`: content where `to` may read it, and
    /// the header alone where it may not.
    Walks: fn serve(from: Who, to: Who, chain: &ChainId) -> Vec<Verdict>;
    /// How many times `at` swept for children that lost their parent.
    Walks: fn sweeps(at: Who) -> usize;

    Merge: fn shown(at: Who, root: Root, entity: &str, field: &str) -> Shown;
    /// A write that names what `by` had seen of the field.
    Merge: fn write_seen(by: Who, root: Root, draft: &Draft) -> Entry;

    /// `proposer` gathers votes from the nodes it can reach and writes the
    /// strict entry if a majority agreed. Each voter keeps its promise
    /// durably.
    StrictCommit: fn commit_strict(proposer: Who, root: Root, draft: &Draft, record: RecordVersion, reachable: &[Who]) -> Verdict;
    /// `voter` votes, or declines because of an earlier promise.
    StrictCommit: fn vote(voter: Who, ballot: &Ballot) -> Option<Vote>;

    ListChange: fn change_nodes(by: Who, change: &ListChange) -> Entry;
    ListChange: fn list_version(at: Who, owner: PrincipalId) -> ListVersion;

    /// The recovery key of this rank replaces the owner's designated nodes.
    Recovery: fn recover(rank: usize, owner: PrincipalId, members: &[(Who, Roles)]) -> Entry;
    /// The recovery key of this rank voids a recovery.
    Recovery: fn void(rank: usize, recovery: &Entry) -> Entry;

    /// The owner's removal of a forked key. It names the last accepted entry
    /// of each branch and the node that continues under a new key.
    KeyReplacement: fn remove_key(by: Who, fork: Fork, last_accepted: &[EntryId], successor: Who) -> Entry;
    /// `who` takes a new key and keeps its node id.
    KeyReplacement: fn replace_key(who: Who) -> PublicKey;
    /// `who` becomes a new node, with a new key and an id of its own.
    KeyReplacement: fn become_new_node(who: Who) -> NodeId;

    Work: fn offer(by: Who, root: Root, name: &str) -> Job;
    Work: fn claim(worker: Who, job: &Job) -> Claim;
    Work: fn effect(worker: Who, claim: &Claim) -> EffectRun;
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

    /// One upgrade that raises every type in `types` to `level` together.
    Levels: fn raise_level(by: Who, root: Root, types: &[TypeName], level: u32) -> Entry;
    Levels: fn level(at: Who, root: Root, ty: &TypeName) -> LevelReading;
    /// A statement of a kind every node must read to keep serving.
    Levels: fn require_statement(by: Who, root: Root, kind: &str) -> Entry;
    Levels: fn serving(at: Who, root: Root) -> bool;
    /// Writes the migrated values and stops before the level is published.
    Levels: fn migrate_values(by: Who, root: Root, ty: &TypeName, level: u32) -> Migration;
    Levels: fn resume_migration(by: Who, root: Root) -> Migration;
    Levels: fn publish_level(by: Who, migration: &Migration) -> Entry;

    /// A session for `person` held by `edge`, whose list of rights covers
    /// these roots and types.
    Sessions: fn session(edge: Who, person: PrincipalId, rights: &[(Root, TypeName)]) -> Session;
    Sessions: fn session_write(session: &Session, root: Root, draft: &Draft) -> Entry;
    /// An entry the edge signs with its own key in the session's name.
    Sessions: fn write_in_session_name(edge: Who, session: &Session, root: Root, draft: &Draft) -> Entry;
    Sessions: fn edge_attempt(session: &Session, attempt: EdgeAttempt) -> Entry;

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
