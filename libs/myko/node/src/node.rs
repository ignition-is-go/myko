mod checks;
mod deciding;
mod seen;
pub mod walk;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    ActsBy, Authority, Began, CONTROL, ChainHead, ChainId, Change, Commands, Content, Control,
    Delivery, Durable, Edit, EntityRef, Entry, EntryId, FieldEdit, FieldEdits, Finish,
    FinishedInSession, FinishedParts, FinishedTransactions, FoundPrincipal, FoundThing, Group,
    Link, ListVersion, Login, Majors, Mark, MigrationId, NodeId, NodeList, Opened, Opens, Origin,
    Part, Payload, Place, Placed, PrincipalId, ProofAccepted, PublicKey, Receipt, RecordVersion,
    Right, Root, RootKind, RuleSet, Salt, Seen, Sequence, SessionTerms, Signer, StartId, Starts,
    Statement, Subject, ThingId, TypeName, Unsigned, Unverified, WallTime,
};
use myko_journal::{Journal, JournalError, NoteEdit, Record, Shelf};

use crate::{
    env::{Env, Hands},
    level::{At, Build, LevelReading, LevelRefused, Levels, Migration, Readiness, Rewrite},
    marks::Marks,
    standing::{
        Body, Kept, Standing,
        engine::{Engine, Moves},
        reference::{openings, standing},
        session,
    },
    state::{Alternate, Changed, Forms, Shown, Sources, State},
    strict::ProposalRefused,
    tree::Tree,
    verdict::{
        Awaiting, ChainStop, Comparison, Fork, HeadReading, Missing, Refusal, SessionOver, Verdict,
    },
};

use checks::Arrived;
pub use deciding::{Outcome, Step, Waiting};
use walk::{Answer, Gap, Walks};

/// The first byte in the name of a note that is not the node's own. Whoever
/// holds the node keeps such notes in its journal, and the node reads none.
pub const OWNER_NOTE: u8 = 0xff;

/// Who a node is: its id and the key it signs with now.
///
/// The id comes from the node's first key and stays when the key is replaced,
/// so the two are held apart.
pub struct Identity<S> {
    pub node: NodeId,
    pub key: S,
}

impl<S: Signer> Identity<S> {
    /// The identity of a node that still signs with its first key.
    #[must_use]
    pub fn first(key: S) -> Self {
        Self {
            node: NodeId::of_first_key(&key.public()),
            key,
        }
    }
}

/// One change a node is asked to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub ty: TypeName,
    pub subject: Subject,
    pub edit: Edit,
    pub authority: Authority,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// The node's own checks did not accept the entry. Nothing was written.
    #[error("the node would not accept its own entry: {0:?}")]
    NotAccepted(Verdict),
    /// A session would list a right that its person does not hold here now. A
    /// guard on the writer, never a receiver's verdict: a grant ends later,
    /// and the write that needs it is judged by it then.
    #[error("the session's person holds no grant for {0:?}")]
    BeyondGrants(Right),
    #[error("the chain has used every number")]
    ChainFull,
    #[error("the node built an entry it cannot use: {0}")]
    Unbuildable(&'static str),
    /// The node found at start that it was rolled back. It writes nothing
    /// under the old key. A guard on the writer, never a receiver's verdict.
    #[error("the node was rolled back and writes nothing under this key")]
    RolledBack,
    /// The root's level does not let this build write it. A guard on the
    /// writer, never a receiver's verdict.
    #[error(transparent)]
    Level(#[from] LevelRefused),
    #[error("only a voter of the root's owner proposes a strict change")]
    NotAVoter,
    #[error("a voter promised the highest round there is")]
    RoundsUsedUp,
    #[error(transparent)]
    Proposal(#[from] ProposalRefused),
}

impl WriteError {
    /// This node knows of no session `id` that holds now.
    #[must_use]
    pub const fn no_session(id: EntryId) -> Self {
        Self::NotAccepted(Verdict::Pending(Awaiting::Statement(id)))
    }
}

/// Whom a write is made for, and what lets this node make it.
#[derive(Clone)]
struct Acting {
    made_for: PrincipalId,
    by: ActsBy,
}

enum Target {
    Found(RootKind),
    Under(Root),
}

pub struct Node<J, S> {
    identity: Identity<S>,
    journal: J,
    env: Env,
    starts: Starts,
    /// Whether an entry of its own was checked since it was opened.
    signs_as_named: bool,
    /// How every entry in the journal stands. The shelves in the journal
    /// are a durable copy of this answer, and it is made again from the
    /// journal at open.
    engine: Engine,
    /// State by field, rebuilt from the journal at open.
    state: State,
    /// What this program reads.
    build: Build,
    /// What the holder said of the forms of values.
    forms: Forms,
    /// The level of each package, rebuilt from the journal at open. It
    /// reads the answer the standing function gave each entry, and judges
    /// nothing itself.
    levels: Levels,
    /// The entries this node keeps and last answered as refused. The sender
    /// of one is told how it stands when it hands it over again.
    refused: BTreeSet<EntryId>,
    /// What each entity is contained in, as the state shows it.
    tree: Tree,
    /// What this node copies, and how far it knows it.
    walks: Walks,
    /// What this node promised and voted, and the versions it tries to
    /// decide.
    deciding: deciding::Deciding,
    /// Which signatures toward decisions it made.
    marks: Marks,
    /// One that it was shown and did not know.
    forgotten: Option<Mark>,
    /// When each peer was last connected, as the transport said.
    seen: BTreeMap<PublicKey, WallTime>,
    /// Why the journal failed, once it has. The node is stopped then.
    failure: Option<JournalError>,
    /// Who checks signatures with it.
    hands: Option<Box<dyn Hands>>,
}

/// A kept entry whose standing in the node, or whose shelf in the journal,
/// is not what the standing function gives for the kept set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    pub entry: EntryId,
    /// What the standing function gives. `None` for an entry the node
    /// lists that the journal does not hold.
    pub reference: Option<Standing>,
    /// What the node answers. `None` when it does not list the entry.
    pub node: Option<Standing>,
    /// The shelf the entry lies on in the journal.
    pub shelf: Option<Shelf>,
}

/// Every record of `journal`, each once.
///
/// The records of a chain come in the order of their numbers. What stands
/// does not depend on the order, but the work does: an entry that arrives
/// before the one it links to waits and is tried again.
fn load<J: Journal>(journal: &J) -> Result<Vec<Record>, JournalError> {
    let mut records = Vec::new();
    let mut listed = BTreeSet::new();
    for chain in journal.chains()? {
        // NOTE(ts): an entry leaves quarantine only after every one before
        // it is stored, so nothing past the first empty number is off the
        // set-aside list. The journal's top is no bound: a quarantined entry can
        // claim any number. Checkpoints (unit 8) let a chain start later
        // than 1, and then this walk starts at the cut the chain links to.
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let found = journal.at(&chain, number)?;
            if found.is_empty() {
                break;
            }
            listed.extend(found.iter().map(|record| record.header().id()));
            records.extend(found);
            at = number.next();
        }
    }
    records.extend(
        journal
            .set_aside()?
            .into_iter()
            .filter(|record| !listed.contains(&record.header().id())),
    );
    Ok(records)
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Opens a node on its journal, and counts the start durably.
    ///
    /// The standing of every entry is made again from the entries the
    /// journal holds, and a shelf that differs is corrected. So a node that
    /// stopped at any point, or whose clock moved while it was stopped,
    /// opens as if it had never stopped.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read or written.
    pub fn open(
        identity: Identity<S>,
        mut journal: J,
        build: Build,
        mut env: Env,
    ) -> Result<Self, JournalError> {
        let starts = journal.start()?;
        let mut start = [0; 16];
        env.entropy.fill(&mut start);
        let mut notes = journal.notes()?;
        notes.retain(|note| note.name.first() != Some(&OWNER_NOTE));
        let seen = seen::take_from(&mut notes)?;
        let walks = Walks::take_from(&mut notes)?;
        let marks = Marks::new(StartId(start), Marks::take_from(&mut notes)?);
        let deciding = deciding::Deciding::load(notes)?;
        let records = load(&journal)?;
        let mut engine = Engine::new(env.clock.now());
        let openings = openings(&records.iter().map(Record::durable).collect::<Vec<_>>());
        for record in &records {
            if let Some(opening) = openings.get(&record.header().chain()) {
                engine.arrive(Kept::of(record.durable(), *opening));
            }
        }
        let mut corrected = Vec::new();
        for record in &records {
            if let Some(standing) = engine.standing(&record.header().id())
                && record.shelf != standing.shelf()
            {
                corrected.push(Record::new(record.durable().clone(), standing.shelf()));
            }
        }
        if !corrected.is_empty() {
            journal.commit(corrected)?;
        }
        let mut node = Self {
            identity,
            journal,
            env,
            starts,
            signs_as_named: false,
            engine,
            state: State::default(),
            build,
            forms: Forms::default(),
            levels: Levels::default(),
            refused: BTreeSet::new(),
            tree: Tree::default(),
            walks,
            deciding,
            marks,
            forgotten: None,
            seen,
            failure: None,
            hands: None,
        };
        node.reindex(&records);
        node.read_labels();
        Ok(node)
    }

    /// Why this node is stopped, or `None` while it runs.
    ///
    /// A commit that fails may still be stored, and the journal cannot say
    /// until it is read again. So a node whose journal failed forgets what
    /// it holds and answers nothing more. Every call that can fail returns
    /// the journal's error, and every other answers that it is stopped, or
    /// as a node that holds nothing. [`Node::close`] hands the journal back,
    /// and [`Node::open`] reads what it stored.
    #[must_use]
    pub const fn failure(&self) -> Option<&JournalError> {
        self.failure.as_ref()
    }

    fn running(&self) -> Result<(), JournalError> {
        self.failure.clone().map_or(Ok(()), Err)
    }

    /// Stops the node when the journal failed. Its memory may be ahead of
    /// the journal then, or behind it, so none of it is kept.
    fn or_stop<T>(&mut self, result: Result<T, JournalError>) -> Result<T, JournalError> {
        if let Err(error) = &result
            && self.failure.is_none()
        {
            self.failure = Some(JournalError(format!(
                "the node is stopped until its journal is opened again: {error}"
            )));
            self.engine = Engine::new(self.env.clock.now());
            self.state = State::default();
            self.levels = Levels::default();
            self.refused = BTreeSet::new();
            self.tree = Tree::default();
            self.walks = Walks::default();
            self.seen = BTreeMap::new();
            self.deciding = deciding::Deciding::default();
        }
        result
    }

    /// Stops the node and hands back its journal.
    #[must_use]
    pub fn close(self) -> J {
        self.journal
    }

    /// Has `hands` check the signatures of what a walk brings. With `None` the
    /// node does so itself, as it does at first.
    pub fn lend(&mut self, hands: Option<Box<dyn Hands>>) {
        self.hands = hands;
    }

    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.identity.node
    }

    #[must_use]
    pub fn key(&self) -> PublicKey {
        self.identity.key.public()
    }

    /// The key this node signs with, for a transport to prove it by. What it
    /// signs starts with a kind of its own, so it can never pass for an entry.
    #[must_use]
    pub const fn signer(&self) -> &S {
        &self.identity.key
    }

    /// The root a chain is under, when this node holds its first entry.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn root_of(&self, chain: &ChainId) -> Result<Option<Root>, JournalError> {
        self.running()?;
        Ok(self.engine.opening(chain).map(|(_, root)| root))
    }

    #[must_use]
    pub const fn starts(&self) -> Starts {
        self.starts
    }

    #[must_use]
    pub const fn journal(&self) -> &J {
        &self.journal
    }

    /// Whether this node has seen `key`, which something permitted names,
    /// sign two entries with one number. It is a report. What a fork holds back is
    /// decided for each chain, from the forked number up.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn is_frozen(&self, key: &PublicKey) -> Result<bool, JournalError> {
        self.running()?;
        Ok(self.engine.is_frozen(key))
    }

    /// Whether this node accepts `entry` for now: by its own clock alone,
    /// or while it does not hold an entry that could take it back: the one a
    /// removal names, or one held as a header alone while no receipt of a
    /// voter covers `entry`. Such an entry is shown as not yet final.
    ///
    /// An entry that is not provisional can still name in
    /// [`Standing::lacks`] what could show that it was withdrawn.
    /// [`Standing::is_settled`] asks for neither.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn is_provisional(&self, entry: &EntryId) -> Result<bool, JournalError> {
        let standing = self.standing_of(entry)?;
        Ok(standing.is_some_and(|standing| standing.provisional))
    }

    /// How this node's checks answer for an entry it holds, as of the last
    /// time the node read its clock. It says why a quarantined or a held
    /// entry is where it is.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn standing_of(&self, entry: &EntryId) -> Result<Option<Standing>, JournalError> {
        self.running()?;
        Ok(self.engine.standing(entry))
    }

    /// The verdict of [`Node::standing_of`].
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn verdict_of(&self, entry: &EntryId) -> Result<Option<Verdict>, JournalError> {
        let standing = self.standing_of(entry)?;
        Ok(standing.map(|standing| standing.verdict))
    }

    /// How many times this node tried an entry or judged one, since it
    /// opened. The cost of an arrival is counted by it.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn judgments(&self) -> Result<u64, JournalError> {
        self.running()?;
        Ok(self.engine.judgments())
    }

    /// Compares what the node answers, and what its journal stores, with
    /// the standing function applied to the entries the journal holds.
    /// A correct node returns nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails.
    pub fn audit(&mut self) -> Result<Vec<Disagreement>, JournalError> {
        self.expire()?;
        let records = load(&self.journal)?;
        let reference = standing(records.iter().map(Record::durable), self.env.clock.now());
        let mut found = Vec::new();
        for record in &records {
            let id = record.header().id();
            let expected = reference.get(&id);
            let node = self.engine.standing(&id);
            let shelved = expected.is_some_and(|expected| expected.shelf() == record.shelf);
            if expected != node.as_ref() || !shelved {
                found.push(Disagreement {
                    entry: id,
                    reference: expected.cloned(),
                    node,
                    shelf: Some(record.shelf),
                });
            }
        }
        let held: BTreeSet<EntryId> = records.iter().map(|record| record.header().id()).collect();
        for id in self.engine.ids().filter(|id| !held.contains(id)) {
            found.push(Disagreement {
                entry: *id,
                reference: None,
                node: self.engine.standing(id),
                shelf: None,
            });
        }
        Ok(found)
    }

    /// The owner of `root`, when this node holds its founding.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn owner_of(&self, root: &Root) -> Result<Option<PrincipalId>, JournalError> {
        self.running()?;
        Ok(self.engine.owner(root).ok().map(|owner| owner.id))
    }

    /// The nodes this node takes as designated for `owner`.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn designated(&self, owner: &PrincipalId) -> Result<Option<NodeList>, JournalError> {
        self.running()?;
        Ok(self
            .engine
            .principal(owner)
            .map(|founding| founding.nodes.clone()))
    }

    /// Founds a principal. Its id is the hash of the entry's header.
    ///
    /// # Errors
    ///
    /// Returns an error if the entry could not be written.
    pub fn found_principal(
        &mut self,
        founding: FoundPrincipal,
    ) -> Result<(PrincipalId, Entry), WriteError> {
        let entry = self.append(
            &Target::Found(RootKind::Principal),
            &Content::FoundPrincipal(founding),
        )?;
        match entry.header().founds() {
            Some(Root::Principal(id)) => Ok((id, entry)),
            _ => Err(WriteError::Unbuildable(
                "a principal founding founds a principal",
            )),
        }
    }

    /// Founds a top-level thing for `owner`.
    ///
    /// # Errors
    ///
    /// Returns an error if the entry could not be written.
    pub fn found_thing(
        &mut self,
        owner: PrincipalId,
        ty: TypeName,
    ) -> Result<(ThingId, Entry), WriteError> {
        let entry = self.append(
            &Target::Found(RootKind::Thing),
            &Content::FoundThing(FoundThing { owner, ty }),
        )?;
        match entry.header().founds() {
            Some(Root::Thing(id)) => Ok((id, entry)),
            _ => Err(WriteError::Unbuildable("a thing founding founds a thing")),
        }
    }

    /// Writes one change under `root`, acting for the root's owner as one of
    /// its designated nodes. The entry is durable before this returns.
    ///
    /// The node states the height of each field, or of the removal, from the
    /// entries the draft names there. A height in the draft is replaced. A
    /// strict draft is written as it was voted. [`Node::decide`] makes one.
    ///
    /// The draft's type names the major its values are in, and that must be
    /// the root's level. The node never relabels a value.
    ///
    /// # Errors
    ///
    /// Returns an error if this node would not accept the entry from another,
    /// or could not make it durable. Nothing is written then.
    pub fn write(&mut self, root: Root, draft: Draft) -> Result<Entry, WriteError> {
        self.write_from(root, draft, None, None)
    }

    fn write_from(
        &mut self,
        root: Root,
        draft: Draft,
        origin: Option<Origin>,
        group: Option<Group>,
    ) -> Result<Entry, WriteError> {
        self.running()?;
        self.at_level(&root, &draft.ty)?;
        let acting = self.for_owner(&root)?;
        let group = group.unwrap_or_else(|| self.group());
        self.change(root, acting, draft, group, origin)
    }

    /// Writes one change under `root` for `made_for`, a principal that this
    /// node is designated by and that holds a grant under the root.
    ///
    /// The entry names one grant, and stands or falls with it. When several
    /// cover the write, the node names one that allows it now, and of those
    /// the one that ends last.
    ///
    /// # Errors
    ///
    /// As [`Node::write`]. Refuses when this node holds no grant that covers
    /// the write. A grant does not lift the level: a build that
    /// does not read the root's level for the type's package writes nothing
    /// of it, whatever the grant covers.
    pub fn write_for(
        &mut self,
        root: Root,
        made_for: PrincipalId,
        draft: Draft,
    ) -> Result<Entry, WriteError> {
        self.running()?;
        self.at_level(&root, &draft.ty)?;
        let grant = self
            .engine
            .grant_for(&root, &made_for, &self.key(), &draft.ty, &draft.subject)
            .ok_or(WriteError::NotAccepted(Verdict::Pending(Awaiting::Grant(
                made_for,
            ))))?;
        let acting = Acting {
            made_for,
            by: ActsBy::Grant {
                grant,
                list: ListVersion::FIRST,
            },
        };
        let group = self.group();
        self.change(root, acting, draft, group, None)
    }

    /// Writes one change under `root` for the root's owner, resting on a
    /// statement that names this node: an acts-for statement, a standing
    /// grant, or a lending that the owner accepted.
    ///
    /// # Errors
    ///
    /// As [`Node::write`]. A node whose statement has not started or has
    /// ended by its own clock writes nothing. A statement does not lift the
    /// level either, as for [`Node::write_for`].
    pub fn write_under(
        &mut self,
        root: Root,
        statement: EntryId,
        draft: Draft,
    ) -> Result<Entry, WriteError> {
        self.running()?;
        self.at_level(&root, &draft.ty)?;
        let acting = self.under(&root, statement)?;
        let group = self.group();
        self.change(root, acting, draft, group, None)
    }

    /// Writes one change under `root` in a session, as the person who signed
    /// in for it. This node is the one that holds the session's key.
    ///
    /// # Errors
    ///
    /// As [`Node::write_for`]. Refuses a session that has ended, and a change
    /// outside its rights.
    pub fn write_in_session(
        &mut self,
        root: Root,
        session: EntryId,
        draft: Draft,
    ) -> Result<Entry, WriteError> {
        let group = self.group();
        let content = self.in_session(root, session, draft, None, group)?;
        self.append(&Target::Under(root), &content)
    }

    /// Writes `drafts` under `root` in a session, one change each, as parts of
    /// the transaction that its origin names. Each names every entry this node
    /// shows as current for what it touches, as [`Node::write_seen`] does.
    ///
    /// Each is checked before the first is written. So a change that the
    /// session or a grant does not cover leaves nothing half done. A stop in
    /// between can, since each change is an entry of its own.
    ///
    /// # Errors
    ///
    /// As [`Node::write_in_session`].
    pub fn write_seen_in_session(
        &mut self,
        root: Root,
        session: EntryId,
        drafts: Vec<(Draft, Origin)>,
    ) -> Result<Vec<Entry>, WriteError> {
        self.write_beside_in_session(root, session, drafts, &BTreeSet::new())
    }

    /// As [`Node::write_seen_in_session`], but replaces none of the entries in
    /// `beside`. A value of theirs that is current stays so, beside what is
    /// written here.
    ///
    /// # Errors
    ///
    /// As [`Node::write_in_session`].
    pub fn write_beside_in_session(
        &mut self,
        root: Root,
        session: EntryId,
        drafts: Vec<(Draft, Origin)>,
        beside: &BTreeSet<EntryId>,
    ) -> Result<Vec<Entry>, WriteError> {
        self.running()?;
        let group = self.group();
        let mut contents = Vec::with_capacity(drafts.len());
        for (draft, origin) in drafts {
            let mut draft = self.naming_seen(root, draft);
            if !beside.is_empty() {
                draft.edit = draft.edit.map_seen(|_, seen| {
                    let seen = seen.entries().iter().copied();
                    Seen::new(seen.filter(|id| !beside.contains(id)).collect())
                });
            }
            contents.push(self.in_session(root, session, draft, Some(origin), group)?);
        }
        for content in &contents {
            self.prepare(&Target::Under(root), content)?;
        }
        contents
            .iter()
            .map(|content| self.append(&Target::Under(root), content))
            .collect()
    }

    /// States under `root` that transactions of a session are at their end,
    /// and names their entries. This node holds the session's key.
    ///
    /// # Errors
    ///
    /// As [`Node::write`], and when `transactions` is empty or names one
    /// twice.
    pub fn finish_in_session(
        &mut self,
        root: Root,
        session: EntryId,
        transactions: Vec<FinishedParts>,
    ) -> Result<Entry, WriteError> {
        let finished = FinishedInSession::new(session, transactions).ok_or(
            WriteError::Unbuildable("a statement names each finished transaction once"),
        )?;
        self.append(&Target::Under(root), &Content::FinishedInSession(finished))
    }

    /// The change that `draft` is in a session. It names the grant it rests
    /// on when the person does not own the root.
    fn in_session(
        &mut self,
        root: Root,
        session: EntryId,
        draft: Draft,
        origin: Option<Origin>,
        group: Group,
    ) -> Result<Content, WriteError> {
        self.running()?;
        self.at_level(&root, &draft.ty)?;
        self.expire()?;
        let (_, person) = self
            .session(&session)?
            .ok_or_else(|| WriteError::no_session(session))?;
        let grant = if self.owner_or_refuse(&root)? == person {
            None
        } else {
            self.engine
                .grant_for(&root, &person, &self.key(), &draft.ty, &draft.subject)
        };
        let acting = Acting {
            made_for: person,
            by: ActsBy::Session {
                session,
                grant,
                proof: None,
            },
        };
        Ok(self.content(root, acting, draft, group, origin))
    }

    /// Of what a service `declares` that it writes, what `login` may be given
    /// in a session with `key`: what the person holds here now. A server asks
    /// for this and for nothing more, so a stolen session is worth no more
    /// than the service was.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is stopped, as [`Node::failure`] says.
    pub fn session_rights(
        &self,
        login: &Login,
        key: &PublicKey,
        declares: impl IntoIterator<Item = Right>,
    ) -> Result<Vec<Right>, JournalError> {
        self.running()?;
        Ok(declares
            .into_iter()
            .filter(|right| self.engine.holds_right(&login.principal, key, right))
            .collect())
    }

    /// What a session says and whose it is, while it holds by what this node
    /// has heard and by its clock now.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is stopped, as [`Node::failure`] says.
    pub fn session(
        &self,
        session: &EntryId,
    ) -> Result<Option<(&SessionTerms, PrincipalId)>, JournalError> {
        self.running()?;
        Ok(self
            .engine
            .session(session, self.env.clock.now())
            .map(|(session, person)| (&session.terms, person)))
    }

    /// Why a session holds no more, in terms that its person knows. `None`
    /// while it holds, as [`Node::session`] says.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is stopped, as [`Node::failure`] says.
    pub fn session_over(&self, session: &EntryId) -> Result<Option<SessionOver>, JournalError> {
        self.running()?;
        Ok(self.engine.session_over(session, self.env.clock.now()))
    }

    /// The pages, logins and providers' keys that `owner` stated and did not
    /// withdraw. A sign-in is checked against these.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is stopped, as [`Node::failure`] says.
    pub fn sign_ins(
        &self,
        owner: &PrincipalId,
    ) -> Result<Vec<(EntryId, &Statement)>, JournalError> {
        self.running()?;
        Ok(self.engine.sign_ins(owner))
    }

    /// The statements and control changes that stand on a voter's acceptance
    /// of a person's proof, where the login, the page, the provider's keys or
    /// the session was withdrawn since. Each comes with what was withdrawn.
    ///
    /// They stand all the same, since one acceptance is enough. Whoever made
    /// a bad one may have reached a voter that had not heard. So the owner
    /// looks at these, and withdraws what it did not mean.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is stopped, as [`Node::failure`] says.
    pub fn accepted_on_withdrawn(&self) -> Result<Vec<(EntryId, Vec<EntryId>)>, JournalError> {
        self.running()?;
        Ok(self.engine.accepted_on_withdrawn())
    }

    /// Writes a statement under `root`.
    ///
    /// # Errors
    ///
    /// Returns an error if this node may not state it, or could not make it
    /// durable. Nothing is written then. Refuses a session whose token says
    /// more than a sign-in needs, or whose rights go beyond what the person
    /// holds here now, and the acceptance of a proof that [`Node::accept_proof`]
    /// would not make.
    pub fn state(&mut self, root: Root, statement: Statement) -> Result<Entry, WriteError> {
        self.running()?;
        if let Statement::ProofAccepted(accepted) = &statement {
            self.engine
                .acceptable(&accepted.entry, self.env.clock.now())
                .map_err(WriteError::NotAccepted)?;
        }
        if let Statement::Session(session) = &statement {
            self.expire()?;
            if let Some(right) = self.engine.right_beyond_grants(session) {
                return Err(WriteError::BeyondGrants(right));
            }
        }
        self.append(
            &Target::Under(root),
            &Content::Statement(Box::new(statement)),
        )
    }

    /// Accepts the proof in `entry` as a voter of the owner, and says so in an
    /// entry of its own. This node judges the proof by its clock now and by
    /// what it has heard, so it is called when the entry arrives.
    ///
    /// # Errors
    ///
    /// Says why the proof is not accepted. Nothing is written then.
    pub fn accept_proof(&mut self, entry: &EntryId) -> Result<Entry, WriteError> {
        self.running()?;
        let root = self
            .engine
            .acceptable(entry, self.env.clock.now())
            .map_err(WriteError::NotAccepted)?;
        self.append(
            &Target::Under(root),
            &Content::Statement(Box::new(Statement::ProofAccepted(ProofAccepted {
                entry: *entry,
            }))),
        )
    }

    /// Acting for the root's owner as one of its designated nodes.
    fn for_owner(&self, root: &Root) -> Result<Acting, WriteError> {
        Ok(Acting {
            made_for: self.owner_or_refuse(root)?,
            by: ActsBy::Designation(ListVersion::FIRST),
        })
    }

    /// Acting for the root's owner under `statement`.
    fn under(&self, root: &Root, statement: EntryId) -> Result<Acting, WriteError> {
        Ok(Acting {
            made_for: self.owner_or_refuse(root)?,
            by: ActsBy::Statement(statement),
        })
    }

    /// Refuses a draft that is not in the shape of the root's level, or
    /// whose level this build does not read. No level governs a control
    /// type.
    fn at_level(&self, root: &Root, ty: &TypeName) -> Result<(), LevelRefused> {
        if &*ty.package == CONTROL {
            return Ok(());
        }
        let level = self.readable_level(root, &ty.package)?.level;
        if ty.major == level {
            Ok(())
        } else {
            Err(LevelRefused::NotAtLevel {
                ty: ty.clone(),
                level,
            })
        }
    }

    /// The content of the change that `draft` is, as `acting` writes it.
    fn content(
        &self,
        root: Root,
        acting: Acting,
        draft: Draft,
        group: Group,
        origin: Option<Origin>,
    ) -> Content {
        let edit = match draft.authority {
            // The votes cover the edit with its heights.
            Authority::Strict(_) | Authority::Level { .. } => draft.edit,
            Authority::Relaxed => draft.edit.map_seen(|field, seen| {
                let height = self
                    .state
                    .height_above(root, &draft.ty, &draft.subject, field, seen);
                seen.clone().at(height)
            }),
        };
        Content::Change(Box::new(Change {
            writer: self.identity.node,
            made_for: acting.made_for,
            by: acting.by,
            group,
            origin,
            ty: draft.ty,
            subject: draft.subject,
            edit,
            authority: draft.authority,
            time: self.env.clock.now(),
        }))
    }

    fn change(
        &mut self,
        root: Root,
        acting: Acting,
        draft: Draft,
        group: Group,
        origin: Option<Origin>,
    ) -> Result<Entry, WriteError> {
        let content = self.content(root, acting, draft, group, origin);
        self.append(&Target::Under(root), &content)
    }

    /// As [`Node::write`], with each field, or the removal, naming every
    /// entry this node shows as current for it. So the change replaces what
    /// its writer saw, and settles a collision it saw.
    ///
    /// # Errors
    ///
    /// As [`Node::write`].
    pub fn write_seen(&mut self, root: Root, draft: Draft) -> Result<Entry, WriteError> {
        self.write_seen_from(root, draft, None, None)
    }

    /// As [`Node::write_seen`], for a change that is part of the transaction
    /// `origin` names and of the command `group`. The node signs for what it
    /// says there. `None` makes the change a command of its own.
    ///
    /// # Errors
    ///
    /// As [`Node::write`].
    pub fn write_seen_from(
        &mut self,
        root: Root,
        draft: Draft,
        origin: Option<Origin>,
        group: Option<Group>,
    ) -> Result<Entry, WriteError> {
        self.running()?;
        let draft = self.naming_seen(root, draft);
        self.write_from(root, draft, origin, group)
    }

    /// `draft`, naming every entry this node shows as current for each field
    /// it touches, or for the subject it removes.
    fn naming_seen(&self, root: Root, mut draft: Draft) -> Draft {
        let Draft {
            ty, subject, edit, ..
        } = &draft;
        let at = self.state_level(&root, ty);
        draft.edit = edit.clone().map_seen(|field, _| match (field, at) {
            (_, None) => Seen::default(),
            (Some(field), Some(at)) => Seen::new(
                self.state
                    .current(root, ty, subject, field, at)
                    .into_iter()
                    .flatten()
                    .map(|alternate| alternate.entry)
                    .collect(),
            ),
            (None, Some(at)) => self.state.seen_by_removal(root, ty, subject, at),
        });
        draft
    }

    /// States under `root` that `transactions` are at their end: every entry
    /// of them before this one in this node's chain is all there is.
    ///
    /// # Errors
    ///
    /// As [`Node::write`], and when `transactions` is empty or names one
    /// twice.
    pub fn finish_transactions(
        &mut self,
        root: Root,
        transactions: Vec<Finish>,
    ) -> Result<Entry, WriteError> {
        let finished = FinishedTransactions::new(self.identity.node, transactions).ok_or(
            WriteError::Unbuildable("a statement names each finished transaction once"),
        )?;
        self.append(
            &Target::Under(root),
            &Content::FinishedTransactions(finished),
        )
    }

    /// States under `root` which commands of this node are stored in part,
    /// which of those are at their end, and which an operator has seen.
    ///
    /// # Errors
    ///
    /// As [`Node::write`], and when no command is named, or one is named
    /// twice.
    pub fn state_commands(
        &mut self,
        root: Root,
        began: Vec<Began>,
        ended: Vec<Group>,
        seen: Vec<Group>,
    ) -> Result<Entry, WriteError> {
        let commands = Commands::new(self.identity.node, began, ended, seen).ok_or(
            WriteError::Unbuildable("a statement names each command once"),
        )?;
        self.append(&Target::Under(root), &Content::Commands(commands))
    }

    /// What this node shows for one field of one subject under `root`, at
    /// the root's level. The major in `ty` plays no part. The answer says
    /// what this node lacks to be sure of it.
    #[must_use]
    pub fn shown(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        field: &str,
    ) -> Answer<Shown> {
        let value = self.read_shown(root, ty, subject, field);
        self.answer_of(&root, &Part::subject(ty, subject), value)
    }

    fn read_shown(&self, root: Root, ty: &TypeName, subject: &Subject, field: &str) -> Shown {
        if self.failure.is_some() {
            return Shown::Stopped;
        }
        let Some(at) = self.state_level(&root, ty) else {
            return Shown::Unknown;
        };
        self.above(ty, at.level)
            .unwrap_or_else(|| self.state.shown(root, ty, subject, field, at))
    }

    /// The writes of one field that nothing replaces at the root's level, in a
    /// collision's order. Those that agree are all here. None when this node
    /// shows no value.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn current(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        field: &str,
    ) -> Result<Vec<Alternate>, JournalError> {
        self.running()?;
        Ok(self
            .state_level(&root, ty)
            .filter(|at| self.above(ty, at.level).is_none())
            .and_then(|at| self.state.current(root, ty, subject, field, at))
            .unwrap_or_default())
    }

    /// What is shown for every field of `ty` when this build does not read
    /// `level`.
    fn above(&self, ty: &TypeName, level: u32) -> Option<Shown> {
        if &*ty.package == CONTROL {
            return None;
        }
        let reads = self.build.reads(&ty.package, level).err()?;
        Some(Shown::NeedsNewer { reads, level })
    }

    /// The level state of `ty` is read at. No level governs a control type,
    /// and each of its forms is a type of its own.
    fn state_level(&self, root: &Root, ty: &TypeName) -> Option<At<'_>> {
        if &*ty.package == CONTROL {
            Some(At::form(ty.major))
        } else {
            self.levels.of(root, &ty.package)
        }
    }

    /// The root's level for `package`, when this build can write there.
    fn readable_level(&self, root: &Root, package: &Arc<str>) -> Result<At<'_>, LevelRefused> {
        let at = self
            .levels
            .of(root, package)
            .ok_or_else(|| LevelRefused::Unrecorded(Arc::clone(package)))?;
        self.can_read(package, at.level)?;
        Ok(at)
    }

    fn can_read(&self, package: &Arc<str>, level: u32) -> Result<(), LevelRefused> {
        self.build
            .reads(package, level)
            .map_err(|reads| LevelRefused::NeedsNewer {
                package: Arc::clone(package),
                reads,
                level,
            })
    }

    /// Where `package` stands under `root`: one answer for every type it
    /// defines.
    #[must_use]
    pub fn level(&self, root: &Root, package: &str) -> LevelReading {
        if self.failure.is_some() {
            return LevelReading::Stopped;
        }
        let Some(At { level, .. }) = self.levels.of(root, package) else {
            return LevelReading::Unrecorded;
        };
        match self.build.reads(package, level) {
            Ok(()) => LevelReading::At(level),
            Err(Some(reads)) => LevelReading::Held { reads, root: level },
            Err(None) => LevelReading::NotLinked { root: level },
        }
    }

    /// The root's level for `package`, and every major that its founding or a
    /// decision named for it. `None` while the root records none.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is stopped, as [`Node::failure`] says.
    pub fn majors(
        &self,
        root: &Root,
        package: &str,
    ) -> Result<Option<(u32, BTreeSet<u32>)>, JournalError> {
        self.running()?;
        let at = self.levels.of(root, package);
        Ok(at.map(|at| (at.level, at.published.clone())))
    }

    /// Every entry under `root` that this node keeps, chain by chain, on the
    /// shelf it lies on.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn records(&self, root: &Root) -> Result<Vec<Record>, JournalError> {
        self.running()?;
        let mut records = Vec::new();
        for chain in self.journal.chains()? {
            if self
                .engine
                .opening(&chain)
                .is_none_or(|(_, under)| under != *root)
            {
                continue;
            }
            let mut next = Some(Sequence::FIRST);
            while let Some(number) = next {
                let found = self.journal.at(&chain, number)?;
                next = number.next().filter(|_| !found.is_empty());
                records.extend(found);
            }
        }
        Ok(records)
    }

    /// The control types that a decision under `root` used and this build
    /// does not read. A node must judge by every control type, so while there
    /// is one it serves nothing of the root.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn unread(&self, root: &Root) -> Result<Vec<&str>, JournalError> {
        self.running()?;
        Ok(self.levels.unread(root, &self.build))
    }

    /// Whether this node may serve what it holds of `root`. A node that holds
    /// a package because the level is above what it reads still serves.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn serves(&self, root: &Root) -> Result<bool, JournalError> {
        Ok(self.unread(root)?.is_empty() && self.engine.holds_founding(root))
    }

    /// The fields this node holds of a subject that its build does not know.
    /// It keeps them and passes them on. Empty when the build states no
    /// fields for the type.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn unknown_fields(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Result<Vec<&str>, JournalError> {
        self.running()?;
        let Some(known) = self.build.fields_of(ty) else {
            return Ok(Vec::new());
        };
        let fields = self.state.fields_of(root, ty, subject);
        Ok(fields.filter(|field| !known.contains(*field)).collect())
    }

    /// Says under `root` which majors this build reads, when that is not
    /// what the node said last. `None` when there is nothing to say.
    ///
    /// Every holder says it, since a level waits for all of them. A node that
    /// is not designated says it under a statement that names it, or under a
    /// grant to a principal that lists it, whatever that covers.
    ///
    /// # Errors
    ///
    /// As [`Node::write`].
    pub fn state_reads(&mut self, root: Root) -> Result<Option<Entry>, WriteError> {
        self.running()?;
        let id = self.identity.node;
        let unsaid: BTreeMap<_, _> = self
            .build
            .packages()
            .iter()
            .filter(|(package, newest)| self.said_reads(root, &id, package) != Some(**newest))
            .map(|(package, newest)| (Arc::clone(package), *newest))
            .collect();
        let Some(edit) = Majors::new(unsaid).and_then(|majors| majors.edit()) else {
            return Ok(None);
        };
        let (ty, subject) = Control::reads(&id);
        let draft = self.naming_seen(
            root,
            Draft {
                ty,
                subject,
                edit,
                authority: Authority::Relaxed,
            },
        );
        let acting = self.acting(&root)?;
        let group = self.group();
        self.change(root, acting, draft, group, None).map(Some)
    }

    /// Whatever lets this node write under `root` now, its designation
    /// first.
    fn acting(&self, root: &Root) -> Result<Acting, WriteError> {
        let key = self.key();
        if !self.engine.lists(root, &key)
            && let Some(statement) = self.engine.speaking(root, &self.identity.node).first()
        {
            return self.under(root, *statement);
        }
        if !self.engine.lists(root, &key)
            && let Some((grant, made_for)) = self.engine.granted_through(root, &key).first()
        {
            return Ok(Acting {
                made_for: *made_for,
                by: ActsBy::Grant {
                    grant: *grant,
                    list: ListVersion::FIRST,
                },
            });
        }
        self.for_owner(root)
    }

    /// The newest major of `package` that `node` said it reads. The least
    /// when it said several at once, as two copies of one node can.
    fn said_reads(&self, root: Root, node: &NodeId, package: &str) -> Option<u32> {
        let (ty, subject) = Control::reads(node);
        self.state
            .current(root, &ty, &subject, package, At::form(ty.major))?
            .into_iter()
            .filter_map(|said| <[u8; 4]>::try_from(said.value?).ok())
            .map(u32::from_be_bytes)
            .min()
    }

    /// For each package with a level under `root`, whether it can rise and
    /// which nodes are in the way. A node that has not said what it reads is
    /// in the way.
    ///
    /// It counts every node that [`Node::holders`] lists. A partial copy can
    /// lack a holder, so a level is raised only on an answer that is complete.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn ready(
        &self,
        root: &Root,
    ) -> Result<Answer<BTreeMap<Arc<str>, Readiness>>, JournalError> {
        self.running()?;
        let holders = self.engine.holders(root);
        let value = self
            .levels
            .all(root)
            .into_iter()
            .map(|(package, level)| {
                let said = holders
                    .iter()
                    .map(|node| (*node, self.said_reads(*root, node, &package)))
                    .collect();
                (package, Readiness::of(level, said))
            })
            .collect();
        Ok(self.of_holders(root, value))
    }

    /// `value`, with what this node lacks to know every holder of `root`.
    fn of_holders<T>(&self, root: &Root, value: T) -> Answer<T> {
        let mut answer = self.answer_of(root, &Part::All, value);
        let unlisted = self.engine.unlisted(root).into_iter().map(Gap::Unjudged);
        answer.gaps.extend(unlisted);
        answer
    }

    /// Every node that may hold something of `root` now: the owner's, each
    /// that a statement names, and those of each principal with a grant. Each
    /// comes with the time that the newest change or receipt it wrote here
    /// states, or `None` when this node holds none.
    ///
    /// A holder that keeps a level from rising and was silent for long shows
    /// here. A person decides about it: removing its grant takes it off this
    /// list.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn holders(
        &self,
        root: &Root,
    ) -> Result<Answer<BTreeMap<NodeId, Option<WallTime>>>, JournalError> {
        self.running()?;
        let mut value: BTreeMap<_, _> = self
            .engine
            .holders(root)
            .into_iter()
            .map(|node| (node, None))
            .collect();
        for chain in self.engine.chains_under(root) {
            // NOTE(ts): back from the newest, so a long chain costs no more.
            let mut at = self.engine.last(&chain).map(|head| head.entry);
            let mut newest = None;
            while let Some(kept) = at.and_then(|id| self.engine.kept(&id)) {
                newest = match &kept.body {
                    Body::Read(Content::Change(change)) => Some((change.writer, change.time)),
                    Body::Read(Content::Receipt(receipt)) => Some((receipt.signer, receipt.time)),
                    _ => None,
                };
                if newest.is_some() {
                    break;
                }
                at = kept.before;
            }
            if let Some((node, time)) = newest
                && let Some(heard) = value.get_mut(&node)
            {
                *heard = (*heard).max(Some(time));
            }
        }
        Ok(self.of_holders(root, value))
    }

    /// Writes every value of `package` under `root` as `to` has it. Nobody
    /// reads them until the level is `to`.
    ///
    /// It can stop at any point and be run again, by this node or another
    /// that holds what it wrote. It then writes what is left, and answers
    /// with the same migration.
    ///
    /// Once the level is `to`, it writes the values that arrived since in an
    /// older shape, each in a field that has no value in the new one. One that
    /// arrived beside a value in the new shape is left for a person to settle.
    ///
    /// # Errors
    ///
    /// Returns an error, with nothing written, when this build cannot read
    /// `to` or cannot bring a value to it. Returns an error if an entry could
    /// not be written. Those before it stand.
    pub fn migrate(&mut self, root: Root, package: &str, to: u32) -> Result<Migration, WriteError> {
        self.migrate_telling(root, package, to, |_, _| {})
    }

    /// As [`Node::migrate`]. It calls `tell` with how many changes it has
    /// written and how many there are, once before the first and then after
    /// each one. That is one for each row, and more for one whose field has
    /// several concurrent values.
    ///
    /// # Errors
    ///
    /// See [`Node::migrate`].
    pub fn migrate_telling(
        &mut self,
        root: Root,
        package: &str,
        to: u32,
        mut tell: impl FnMut(usize, usize),
    ) -> Result<Migration, WriteError> {
        self.running()?;
        let package: Arc<str> = package.into();
        let at = self.readable_level(&root, &package)?;
        self.can_read(&package, to)?;
        let id = MigrationId::of(&root, &package, to);
        if to >= at.level {
            let acting = self.for_owner(&root)?;
            let rewrites = self.rewrites(root, &package, at, to)?;
            let total = rewrites.len();
            tell(0, total);
            for (done, (draft, group)) in (1..).zip(rewrites) {
                self.change(root, acting.clone(), draft, group, None)?;
                tell(done, total);
            }
        }
        let mut values = Vec::new();
        for entry in self.state.of_migration(root, &package, to) {
            if let Some(record) = self.journal.entry(&entry)?
                && let Delivery::Full(entry) = record.delivery()
            {
                values.push(entry.clone());
            }
        }
        Ok(Migration {
            id,
            root,
            package,
            to,
            values,
        })
    }

    /// How many changes [`Node::migrate`] has left to write. It writes none.
    ///
    /// # Errors
    ///
    /// Returns the error that a migration would refuse with.
    pub fn left_to_migrate(&self, root: Root, package: &str, to: u32) -> Result<usize, WriteError> {
        self.running()?;
        let package: Arc<str> = package.into();
        let at = self.readable_level(&root, &package)?;
        self.can_read(&package, to)?;
        if to < at.level {
            return Ok(0);
        }
        Ok(self.rewrites(root, &package, at, to)?.len())
    }

    fn unmigrated(
        &self,
        root: Root,
        package: &str,
        at: At<'_>,
        to: u32,
    ) -> Vec<(TypeName, Subject, Vec<Rewrite>)> {
        let own = ChainId::of(&self.key(), &root);
        self.state
            .unmigrated((root, package), at, to, (&self.forms, &own))
    }

    /// Tells this node which values are in another form than their major says
    /// to this program. A node that is opened again is told again.
    pub fn know_forms(&mut self, forms: Forms) {
        self.forms = forms;
    }

    /// Who wrote the accepted changes of the subject up to the major in `ty`.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed, as for
    /// [`Node::fields`].
    pub fn changed(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Result<Changed, JournalError> {
        self.running()?;
        let own = ChainId::of(&self.key(), &root);
        Ok(self.state.changed(root, ty, subject, &own))
    }

    /// Whose changes the values are from that [`Node::fields`] shows of the
    /// subject. Nothing is there while the package has no level.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed, as for
    /// [`Node::fields`].
    pub fn sources(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Result<Sources, JournalError> {
        self.running()?;
        let own = ChainId::of(&self.key(), &root);
        let at = self.state_level(&root, ty);
        Ok(at.map_or_else(Sources::default, |at| {
            self.state.sources(root, ty, subject, at, &own)
        }))
    }

    /// Whose changes the values were from that this node's newest removal of
    /// the subject took away.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed, as for
    /// [`Node::fields`].
    pub fn removed_sources(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Result<Sources, JournalError> {
        self.running()?;
        let own = ChainId::of(&self.key(), &root);
        Ok(self.state.removed_sources(root, ty, subject, &own))
    }

    /// The changes a migration has left to write, each with its id. One change
    /// holds one value for each field of a subject. A field with several
    /// concurrent values takes several.
    fn rewrites(
        &self,
        root: Root,
        package: &Arc<str>,
        at: At<'_>,
        to: u32,
    ) -> Result<Vec<(Draft, Group)>, LevelRefused> {
        let id = MigrationId::of(&root, package, to);
        let mut drafts = Vec::new();
        for (ty, subject, rewrites) in self.unmigrated(root, package, at, to) {
            let subject = self.subject_at(&root, subject, package, to);
            let mut rounds: Vec<(BTreeSet<Box<str>>, Vec<FieldEdit>)> = Vec::new();
            for rewrite in rewrites {
                let value = rewrite
                    .value
                    .map(|value| self.build.upgrade(&rewrite.ty, &rewrite.field, &value, to))
                    .transpose()?
                    .flatten();
                let edit = FieldEdit {
                    field: (*rewrite.field).into(),
                    value: value.map(Payload::new),
                    seen: Seen::new(rewrite.names),
                };
                match rounds
                    .iter_mut()
                    .find(|(fields, _)| !fields.contains(&rewrite.field))
                {
                    Some((fields, edits)) => {
                        fields.insert(rewrite.field);
                        edits.push(edit);
                    }
                    None => rounds.push((BTreeSet::from([rewrite.field]), vec![edit])),
                }
            }
            drafts.extend(
                rounds
                    .into_iter()
                    .filter_map(|(_, edits)| FieldEdits::new(edits))
                    .map(|edits| {
                        let group = id.group(&edits);
                        let draft = Draft {
                            ty: TypeName {
                                major: to,
                                ..ty.clone()
                            },
                            subject: subject.clone(),
                            edit: Edit::Fields(edits),
                            authority: Authority::Relaxed,
                        };
                        (draft, group)
                    }),
            );
        }
        Ok(drafts)
    }

    /// `subject` with the types of an edge's ends at `to` for `package` and
    /// at the root's level for any other.
    fn subject_at(&self, root: &Root, subject: Subject, package: &str, to: u32) -> Subject {
        let Subject::Edge {
            mut from,
            to: mut end,
        } = subject
        else {
            return subject;
        };
        for ty in [&mut from.ty, &mut end.ty] {
            ty.major = if &*ty.package == package {
                to
            } else {
                self.levels
                    .of(root, &ty.package)
                    .map_or(ty.major, |at| at.level)
            };
        }
        Subject::Edge { from, to: end }
    }

    /// The migrations under `root` that wrote values and whose level is not
    /// published, as the package and the major each goes to.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn unpublished(&self, root: Root) -> Result<Vec<(Arc<str>, u32)>, JournalError> {
        self.running()?;
        let mut written = self.state.migrations(root);
        written.retain(|(package, major)| {
            self.levels
                .of(&root, package)
                .is_some_and(|at| *major > at.level)
        });
        Ok(written.into_iter().collect())
    }

    /// The one change that raises each of these packages, and the version of
    /// the level record it takes. [`Node::decide`] puts it to the
    /// owner's voters.
    ///
    /// # Errors
    ///
    /// Refuses a level that is not a raise, that this build does not read,
    /// or that breaks what a package needs of another. Refuses while a
    /// migration to the new level has begun, or this build could run one,
    /// and values are left.
    pub fn draft_levels(
        &self,
        root: Root,
        raises: &BTreeMap<Arc<str>, u32>,
    ) -> Result<(Draft, RecordVersion), LevelRefused> {
        if self.failure.is_some() {
            return Err(LevelRefused::Stopped);
        }
        let mut after = self.levels.all(&root);
        for (package, to) in raises {
            self.build.may_sign(package, *to)?;
            after.insert(Arc::clone(package), *to);
            if let Some(at) = self.levels.of(&root, package) {
                if *to <= at.level {
                    return Err(LevelRefused::NotARaise {
                        package: Arc::clone(package),
                        level: at.level,
                    });
                }
                let migrates = self.build.upgrades(package, at.level)
                    || !self.state.of_migration(root, package, *to).is_empty();
                if migrates && !self.unmigrated(root, package, at, *to).is_empty() {
                    return Err(LevelRefused::Unmigrated {
                        package: Arc::clone(package),
                        to: *to,
                    });
                }
            }
        }
        if let Some(broken) = self.build.broken_by(&after) {
            return Err(broken);
        }
        let edit = Majors::new(raises.clone())
            .and_then(|majors| majors.edit())
            .ok_or(LevelRefused::NothingToRaise)?;
        let (ty, subject) = Control::levels();
        Ok((
            Draft {
                ty,
                subject,
                edit,
                authority: Authority::Relaxed,
            },
            self.levels.next_record(&root),
        ))
    }

    /// Every field of one subject that this node holds an accepted change of,
    /// ordered by name, with what it shows for each. A field that was deleted
    /// is there, and so is one whose subject was removed. Nothing is there
    /// while the package has no level.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. A stopped node holds
    /// nothing, and an empty answer would read as a subject that is not
    /// there.
    pub fn fields(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Result<impl Iterator<Item = (&str, Shown)>, JournalError> {
        self.running()?;
        let at = self.state_level(&root, ty);
        let held = at.and_then(|at| self.above(ty, at.level));
        Ok(at
            .into_iter()
            .flat_map(move |at| self.state.fields(root, ty, subject, at))
            .map(move |(field, shown)| (field, held.clone().unwrap_or(shown))))
    }

    /// The newest major at which an accepted change removed the subject.
    /// `None` when none did. The major in `ty` plays no part.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed, as for
    /// [`Node::fields`].
    pub fn removed_at(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Result<Option<u32>, JournalError> {
        self.running()?;
        Ok(self.state.removed_at(root, ty, subject))
    }

    /// Every subject under `root` that this node holds an accepted change
    /// of, ordered by type. A removed subject is there. The major in a type
    /// is 0, since a subject is the same at every major.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed, as for
    /// [`Node::fields`].
    pub fn subjects(
        &self,
        root: Root,
    ) -> Result<impl Iterator<Item = (&TypeName, &Subject)>, JournalError> {
        self.running()?;
        Ok(self.state.subjects(root))
    }

    /// Signs a receipt for every chain this node holds under `root`. A chain
    /// whose key nothing permitted names is left out.
    ///
    /// The receipt covers what this node can judge. The head of a chain ends
    /// before the first entry whose right it cannot judge yet, because it lacks
    /// the content or something that the right rests on. A later receipt goes
    /// on from there once that arrives.
    ///
    /// The receipt also names each removal under `root` that this node holds
    /// and that no earlier receipt in its chain names, so that what it covers
    /// from now on is not taken for work that was finished before. Apart from
    /// those it names the ends that count here of the sessions it covers
    /// something of.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is not a receipt signer for the root's
    /// owner, or could not make the receipt durable.
    pub fn sign_receipt(&mut self, root: Root) -> Result<Entry, WriteError> {
        self.running()?;
        let owner = self.owner_or_refuse(&root)?;
        let own = ChainId::of(&self.key(), &root);
        let heads = self
            .engine
            .chains_under(&root)
            .into_iter()
            .filter_map(|chain| self.engine.head_to_name(&own, &chain))
            .collect();
        let receipt = Receipt::new(
            owner,
            ListVersion::FIRST,
            self.identity.node,
            heads,
            self.env.clock.now(),
        )
        .ok_or(WriteError::Unbuildable("a receipt names each chain once"))?
        .naming(self.engine.removals_to_name(&root, &own))
        .ending(self.engine.ends_to_name(&root, &own));
        self.append(&Target::Under(root), &Content::Receipt(receipt))
    }

    /// The chains under `root` that a receipt of this node does not cover to
    /// their end: at which entry each stops, since when, and what is missing.
    /// Work past such an entry is never finished by this node's word. An
    /// operator reads it. Nothing is logged for it. An entry that is refused for
    /// good stops nothing, with or without its place in its chain.
    ///
    /// It says the same on a node that signs no receipts, of the receipts that
    /// one would sign that holds what this node does. It looks at every chain
    /// the node holds.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. A stopped node holds
    /// nothing, and an empty answer would read as nothing in the way.
    pub fn receipt_stops(&self, root: &Root) -> Result<Vec<ChainStop>, JournalError> {
        self.running()?;
        let own = ChainId::of(&self.key(), root);
        Ok(self.engine.stops(root, &own))
    }

    /// Takes an entry, or a withheld header, from another node.
    ///
    /// Of an entry with a token that says more than a sign-in needs it keeps
    /// the header alone, and says which claim it refused.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. A verdict is not an error.
    /// The node is stopped then, as [`Node::failure`] says.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Verdict, JournalError> {
        self.running()?;
        match Unverified::decode(bytes) {
            Ok(unverified) => {
                let verdict = self.admit(unverified.into(), |_, _| Ok(true))?;
                // Nothing is turned away here.
                Ok(verdict.unwrap_or(Verdict::Duplicate))
            }
            Err(malformed) => Ok(Verdict::Refused(Refusal::Malformed(malformed))),
        }
    }

    /// Takes an entry when `is_wanted` says so. It is asked of an entry that
    /// has its place here and is not held yet, or as a header alone. `None`
    /// when it says no, and then nothing is kept.
    fn admit(
        &mut self,
        arrived: Arrived,
        is_wanted: impl FnOnce(&mut Self, &Kept) -> Result<bool, JournalError>,
    ) -> Result<Option<Verdict>, JournalError> {
        self.expire()?;
        let header = arrived.header();
        let known = header.opening();
        let Some(opening) = known.or_else(|| self.opening_of(&header.chain())) else {
            return Ok(Some(Verdict::Refused(Refusal::UnknownChain(
                header.chain(),
            ))));
        };
        // NOTE(ts): before the signature is checked, so what this node does not
        // copy costs it no more than reading a header.
        let root = opening.1;
        if self.engine.kept(&header.id()).is_none()
            && !self.is_copied(&root)
            && !(header.founds() == Some(root) && self.engine.awaits_founding(&root, None))
        {
            return Ok(Some(Verdict::NotCopied(root)));
        }
        let verified = match arrived.verify(&opening.0) {
            Ok(verified) => verified,
            Err(unsound) => return Ok(Some(Verdict::Refused(Refusal::Unsound(unsound)))),
        };
        let durable = match verified.placed() {
            Placed::Durable(durable) => durable,
            // NOTE(ts): a transient entry is held in memory for its lifetime
            // and never journaled. This build has no such memory yet.
            Placed::Transient(_) => return Ok(Some(Verdict::Unjudged(Missing::Transient))),
        };
        let id = durable.header().id();
        // NOTE(ts): what such a token says stays off this disk. The header
        // is kept, since the entries after it link to it.
        let breach = match durable.delivery() {
            Delivery::Full(entry) => match entry.open() {
                Ok(Opened::Content(content)) => session::breach(&content),
                _ => None,
            },
            Delivery::Withheld(_) => None,
        };
        let durable = if breach.is_some() {
            durable.withheld()
        } else {
            durable
        };
        let held = self.engine.kept(&id).map(Kept::is_full);
        if held == Some(true)
            || (held.is_some() && matches!(durable.delivery(), Delivery::Withheld(_)))
        {
            let verdict = breach.map_or_else(|| self.again(&id), Verdict::Refused);
            return Ok(Some(verdict));
        }
        let kept = Kept::of(&durable, opening);
        if held != Some(true)
            && let Some(lender) = self.uninvited(&kept)
        {
            return Ok(Some(Verdict::NotCopied(lender)));
        }
        // NOTE(ts): an entry with no place in its chain is not kept. One
        // whose content is refused is, since the entries after it link to
        // it, and a node that holds its header alone keeps them.
        if held.is_none()
            && self.engine.would(&kept).verdict == Verdict::Refused(Refusal::BrokenLink)
        {
            return Ok(Some(Verdict::Refused(Refusal::BrokenLink)));
        }
        if !is_wanted(self, &kept)? {
            return Ok(None);
        }
        self.take(durable, kept)?;
        self.end_left_out(root, &id)?;
        if let Some(refusal) = breach {
            return Ok(Some(Verdict::Refused(refusal)));
        }
        self.look_for_forgotten(&opening.1, &id);
        self.end_overtaken()?;
        let verdict = self
            .engine
            .standing(&id)
            .map_or(Verdict::Duplicate, |standing| standing.verdict);
        if matches!(verdict, Verdict::Refused(_)) {
            self.refused.insert(id);
        }
        Ok(Some(verdict))
    }

    /// The answer to an entry this node already holds. A sender that was
    /// told an entry is refused hands it over again, and hears how it stands
    /// now.
    fn again(&mut self, id: &EntryId) -> Verdict {
        match self.engine.standing(id).map(|standing| standing.verdict) {
            Some(refused @ Verdict::Refused(_)) => {
                self.refused.insert(*id);
                refused
            }
            Some(verdict) if self.refused.remove(id) => verdict,
            _ => Verdict::Duplicate,
        }
    }

    /// The entries under `root` that this node keeps for the owner and does
    /// not show, each with the reason: those past a fork, those that the
    /// statement they name did not allow, and those that are refused. One
    /// that names an entry in [`Standing::lacks`] may stand once this node
    /// holds that entry whole.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn held(&self, root: &Root) -> Result<Vec<(EntryId, Standing)>, JournalError> {
        self.running()?;
        Ok(self
            .journal
            .set_aside()?
            .iter()
            .filter(|record| {
                record.shelf == Shelf::Held
                    && self
                        .engine
                        .opening(&record.header().chain())
                        .is_some_and(|(_, under)| under == *root)
            })
            .filter_map(|record| {
                let id = record.header().id();
                Some((id, self.engine.standing(&id)?))
            })
            .collect())
    }

    /// Reads the clock, and judges again every entry whose standing the
    /// clock decides: held when its statement ended, shown when its
    /// statement started. A node calls it as often as it shows entries.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. The node is stopped then, as
    /// [`Node::failure`] says.
    pub fn expire(&mut self) -> Result<(), JournalError> {
        self.running()?;
        let moves = self.engine.tick(self.env.clock.now());
        let stored = self.commit(None, moves);
        self.or_stop(stored)
    }

    /// The newest entry of `chain` in this node's copy, with its standing.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn head(&self, chain: &ChainId) -> Result<HeadReading, JournalError> {
        self.running()?;
        Ok(self.read_head(chain))
    }

    fn read_head(&self, chain: &ChainId) -> HeadReading {
        let Some((key, root)) = self.engine.opening(chain) else {
            return HeadReading::Unknown;
        };
        let Some(copy) = self.engine.tip(chain) else {
            return HeadReading::Unknown;
        };
        if let Some(number) = self.engine.fork_point(chain) {
            return HeadReading::Forked(Fork {
                key,
                chain: *chain,
                number,
            });
        }
        // NOTE(ts): the furthest head each receipt signer of the root's owner
        // named, below the fork of the signer's own chain.
        let known = self.engine.owner(&root).ok().and_then(|owner| {
            owner
                .nodes
                .members()
                .iter()
                .filter_map(|member| {
                    self.engine
                        .furthest_head(&ChainId::of(&member.key, &root), chain)
                })
                .max_by_key(|head| head.number)
        });
        match known {
            Some(known) if known.number > copy.number => HeadReading::Behind { copy, known },
            _ => HeadReading::Current(copy),
        }
    }

    /// The lowest number of `chain` whose content this node does not hold.
    /// `None` when it holds every entry of the chain whole.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn first_withheld(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.running()?;
        Ok(self.engine.first_withheld(chain))
    }

    /// Compares another node's head of a chain with this node's copy.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn compare(&self, theirs: &ChainHead) -> Result<Comparison, JournalError> {
        self.running()?;
        let mine = match self.read_head(&theirs.chain) {
            HeadReading::Unknown => return Ok(Comparison::Unknown),
            HeadReading::Forked(_) => return Ok(Comparison::Diverged),
            HeadReading::Current(mine) | HeadReading::Behind { copy: mine, .. } => mine,
        };
        Ok(if mine.entry == theirs.entry {
            Comparison::Same
        } else if theirs.number > mine.number {
            Comparison::TheyAreAhead
        } else if self
            .journal
            .at(&theirs.chain, theirs.number)?
            .iter()
            .any(|record| record.header().id() == theirs.entry)
        {
            Comparison::WeAreAhead
        } else {
            Comparison::Diverged
        })
    }

    fn group(&mut self) -> Group {
        let mut group = [0; 16];
        self.env.entropy.fill(&mut group);
        Group(group)
    }

    fn owner_or_refuse(&self, root: &Root) -> Result<PrincipalId, WriteError> {
        self.engine
            .owner(root)
            .map(|owner| owner.id)
            .map_err(|awaiting| WriteError::NotAccepted(Verdict::Pending(awaiting)))
    }

    fn append(&mut self, target: &Target, content: &Content) -> Result<Entry, WriteError> {
        let (entry, durable, kept) = self.prepare(target, content)?;
        self.take(durable, kept)?;
        Ok(entry)
    }

    /// The next entry of this node's chain with `content`, once the node
    /// would accept it. Nothing is written.
    fn prepare(
        &mut self,
        target: &Target,
        content: &Content,
    ) -> Result<(Entry, Durable, Kept), WriteError> {
        if let Some(refusal) = session::breach(content) {
            return Err(WriteError::NotAccepted(Verdict::Refused(refusal)));
        }
        self.expire()?;
        let key = self.key();
        let place = match target {
            Target::Found(kind) => Place::First {
                key,
                opens: Opens::Founding(*kind),
            },
            Target::Under(root) => {
                let chain = ChainId::of(&key, root);
                // NOTE(ts): a node whose own chain forked writes nothing
                // more in it. Key replacement gives it a new key.
                if self.engine.fork_point(&chain).is_some() {
                    return Err(WriteError::NotAccepted(Verdict::Held));
                }
                match self.engine.last(&chain) {
                    None => Place::First {
                        key,
                        opens: Opens::Under(*root),
                    },
                    Some(head) => Place::Next(Link::after(&head).ok_or(WriteError::ChainFull)?),
                }
            }
        };
        let mut salt = [0; 32];
        self.env.entropy.fill(&mut salt);
        let unsigned = Unsigned::new(RuleSet::CURRENT, self.starts, place, content, Salt(salt));
        // NOTE(ts): the first entry since the node was opened shows that the
        // signer signs with the key it names. The check costs more than all
        // the rest of a write, so the entries after it go without.
        let verified = if self.signs_as_named {
            unsigned.sign_own(&self.identity.key)
        } else {
            let entry = unsigned.sign(&self.identity.key);
            Unverified::from(Delivery::Full(entry))
                .verify(&key)
                .map_err(|_| WriteError::Unbuildable("the node's key did not sign its own entry"))?
        };
        self.signs_as_named = true;
        let Delivery::Full(entry) = verified.delivery().clone() else {
            return Err(WriteError::Unbuildable(
                "a node's own write has its content",
            ));
        };
        let Placed::Durable(durable) = verified.placed() else {
            return Err(WriteError::Unbuildable("a node's own write is numbered"));
        };
        let opening = match durable.header().opening() {
            Some(opening) => opening,
            None => self
                .engine
                .opening(&durable.header().chain())
                .ok_or(WriteError::Unbuildable("a later entry of a chain not held"))?,
        };
        // NOTE(ts): a node's own entry passes the checks a received one
        // does, and nothing is written unless it is accepted. A quarantined
        // entry in the node's own chain would fork it on the next write.
        let kept = Kept::of(&durable, opening);
        let would = self.engine.would(&kept);
        if would.verdict == Verdict::Accepted {
            Ok((entry, durable, kept))
        } else {
            Err(WriteError::NotAccepted(would.verdict))
        }
    }

    /// Takes `durable` into the kept set and stores it, with every entry
    /// it moves to another shelf, in one commit. So a node that stops in
    /// between never shows a write past a removal.
    fn take(&mut self, durable: Durable, kept: Kept) -> Result<(), JournalError> {
        let moves = self.engine.arrive(kept);
        let stored = self.commit(Some(durable), moves);
        self.or_stop(stored)
    }

    /// Stores what the engine already answers. Its callers stop the node
    /// when this fails.
    fn commit(&mut self, arrival: Option<Durable>, moves: Moves) -> Result<(), JournalError> {
        let mut batch = Vec::new();
        let new = arrival.as_ref().map(|durable| durable.header().id());
        if let Some(durable) = arrival {
            let onto = self
                .engine
                .standing(&durable.header().id())
                .map_or(Shelf::Quarantined, |standing| standing.shelf());
            batch.push(Record::new(durable, onto));
        }
        for (id, onto) in moves {
            if Some(id) != new
                && let Some(mut record) = self.journal.entry(&id)?
            {
                record.shelf = onto;
                batch.push(record);
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        // NOTE(ts): a sole voter signs its decision here, and the count of
        // what it signed is stored in the same commit.
        let counted = self.marks.unstored().map(NoteEdit::Keep);
        self.journal
            .commit_noted(batch.clone(), counted.into_iter().collect())?;
        self.marks.are_stored();
        self.reindex(&batch);
        Ok(())
    }

    /// Takes what these records say, as they stand now, into everything this
    /// node answers from.
    fn reindex(&mut self, records: &[Record]) {
        let mut releveled = BTreeSet::new();
        let (levels, _) = Control::levels();
        for record in records {
            let id = record.header().id();
            if let Some((_, root)) = self.engine.opening(&record.header().chain())
                && let Some(standing) = self.engine.standing(&id)
            {
                self.state.index(root, record, &standing);
                self.levels.index(root, record, &standing);
                if let Some(kept) = self.engine.kept(&id) {
                    self.walks.index(kept);
                    if kept.is_change_of(&levels) {
                        releveled.insert(root);
                    }
                    // NOTE(ts): whatever its standing is. That can change,
                    // and what the entry says does not.
                    if let Some(placing) = self.placing(kept) {
                        self.follow(root, &placing);
                    }
                }
            }
        }
        let mut touched = self.state.take_touched();
        if !self.build.has_containers() {
            return;
        }
        // NOTE(ts): the values an entity shows are those of the root's level,
        // so what contains it can change when the level does.
        for root in releveled {
            touched.extend(self.state.subjects(root).filter_map(|(ty, subject)| {
                let Subject::Entity(id) = subject else {
                    return None;
                };
                let entity = EntityRef {
                    ty: ty.clone(),
                    id: id.clone(),
                };
                Some((root, entity))
            }));
        }
        for (root, entity) in touched {
            let container = self.container_of(root, &entity);
            self.tree.put(root, entity, container);
        }
    }

    /// What this node shows `entity` to be contained in. An entity with
    /// several concurrent values in a field it is read from is contained in
    /// what the least of them says, on every node alike.
    fn container_of(&self, root: Root, entity: &EntityRef) -> Option<EntityRef> {
        let read = self.build.container(&entity.ty)?;
        let at = self.levels.of(&root, &entity.ty.package)?;
        self.build.reads(&entity.ty.package, at.level).ok()?;
        let subject = Subject::Entity(entity.id.clone());
        // NOTE(ts): an entity whose every change was taken back is contained
        // in nothing, as on a node that never accepted one.
        self.state.current(root, &entity.ty, &subject, "", at)?;
        let value = read.field().and_then(|field| {
            self.state
                .current(root, &entity.ty, &subject, field, at)?
                .into_iter()
                .filter_map(|alternate| alternate.value)
                .min()
        });
        read.of(&entity.id, value.as_deref())
    }
}
