//! The node as a voter and as a proposer.
//!
//! The rules are in [`crate::strict`] and [`crate::line`]. Here is what they
//! run on: what this node keeps of each owner's sequence, what it was asked to
//! have decided, its journal, and the entries that carry a decision once there
//! is one.
//!
//! Every answer is made in one order. The rules say what the node must keep,
//! the journal stores it, and then the message is handed back to be sent.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry as MapEntry};

use myko_entry::{
    Acceptance, Act, Admission, Authority, Backing, Beside, ChainHead, ChainId, Content, Control,
    Cut, Decided, Decision, DecisionId, Entry, EntryId, Finished, Following, Keeps, KeptVote,
    KeyRemoval, Leaf, ListChange, ListRefused, Majors, Marked, Member, Message, Motion, NextList,
    NodeId, NodeList, OtherList, OwnRound, PrincipalId, Promise, PublicKey, ReceiptStatement,
    RecordChange, RecordId, RecordVersion, RemovalRefused, Root, Round, Said, Salt, SignedReads,
    Signer, StatedReceipts, Strict, Term, Vote, WallTime, Wants, is_majority,
};
use myko_journal::{Journal, JournalError, Note};

use super::{
    Draft, Node, Takes, Target, WriteError,
    handing::{Descent, TwoLists},
};
use crate::{
    level::LevelRefused,
    line::{DecisionRefused, LastChange, Line, NotTaken},
    standing::engine::{Engine, Moves},
    strict::{Attempt, Choice, ProposalRefused, Seat, Unsigned, Voter},
    verdict::{Awaiting, Verdict},
};

/// What came of one call: the messages to send, and what the caller learned.
/// Everything a message says is durable already.
#[derive(Debug, Default)]
#[must_use]
pub struct Step {
    pub send: Vec<(NodeId, Message)>,
    pub outcomes: Vec<Outcome>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// This decision is finished. This node proposed it, or it holds something
    /// that this node was asked for. The entries carry it.
    ///
    /// An entry is missing when this node cannot write it, such as when its own
    /// chain is forked, or when another node wrote it already.
    /// [`Node::uncarried`] names what nobody wrote as far as this node knows.
    Decided {
        finished: Box<Finished>,
        entries: Vec<Entry>,
    },
    /// Other voters finished these, and this node holds them now.
    Learned(Vec<DecisionId>),
    /// The change that was asked for is not the next one of its record. This
    /// is the last one that is finished. Nothing is asked for any more.
    NotNext { record: RecordId, last: LastChange },
    /// Nothing is half decided, and nothing was asked for.
    Nothing,
    /// A voter's own round is this one, which is not below the one asked
    /// for. The try can still succeed with other voters. The caller chooses
    /// when to try again, and waits a random time so that two proposers do not
    /// keep each other from finishing. Each new try is one number higher, as
    /// no voter goes further at once. So a node that is several numbers behind
    /// tries again as many times, and needs no wait between them.
    Outranked(Round),
    /// This voter did not say that it reads the level asked for. It reads
    /// these, or it stated none of the packages. The level can still be
    /// decided when a majority of the others reads it.
    NotReady {
        root: Root,
        voter: NodeId,
        reads: Option<Majors>,
    },
    /// The proposal breaks a rule. This node signed nothing for it. When the
    /// proposal was its own, what was asked for is asked for no more.
    Refused(ProposalRefused),
    /// The message shows a signature of this node that its journal does not
    /// count. The node was put back to an older copy of its disk, or another
    /// one runs with its key. It took a new admission, which no list names. So
    /// it signs nothing toward a decision and no receipt, until a decision that
    /// is made without it adds it again.
    Forgotten(Marked),
    /// Another finished change follows a list that this node holds a change of.
    /// It does not take it, and keeps it as proof. [`Node::two_lists`] has all
    /// of them.
    TwoLists(TwoLists),
}

/// What a removal of a key does to the work that is finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removing {
    /// It leaves everything that a receipt covers. It also leaves what this
    /// node accepts of the chain, when that has one branch.
    KeepsFinished,
    /// It leaves what is up to these entries, one for each branch, and cuts
    /// receipted work after them. The decision lists what it cuts. With no
    /// entry it cuts the whole chain. If the key founded the thing there, the
    /// thing is gone with all that is under it.
    Here(Vec<ChainHead>),
}

/// A place that is not finished as far as this node knows, and what it is
/// held up by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub owner: PrincipalId,
    /// The decision that the place is right above.
    pub below: DecisionId,
    /// What this node voted for there.
    pub voted: Option<Decision>,
    /// The changes of records that this node was asked for.
    pub wanted: Vec<RecordId>,
    /// The round this node last took part in. Its proposer is the one that
    /// could finish the place without a new round.
    pub round: Option<Round>,
    pub since: WallTime,
    /// Whether this node signs no receipts until the place is finished.
    pub is_stating: bool,
    /// The voters this node knows to have given all it asked for.
    pub answered: Vec<NodeId>,
    /// The voters that did not.
    pub missing: Vec<NodeId>,
}

impl From<&Draft> for Motion {
    fn from(draft: &Draft) -> Self {
        Self {
            ty: draft.ty.clone(),
            subject: draft.subject.clone(),
            edit: draft.edit.clone(),
            ready: draft.authority.ready().to_vec(),
        }
    }
}

/// What this node was asked to have decided for one owner.
#[derive(Default)]
struct Wishes {
    changes: BTreeMap<RecordId, (RecordVersion, Motion)>,
    list: Option<NodeList>,
    removals: BTreeMap<(Root, PublicKey), Removing>,
    /// Whether the place is to be finished even with nothing in it.
    place: bool,
}

impl Wishes {
    fn is_empty(&self) -> bool {
        self.changes.is_empty() && !self.needs_receipts() && !self.place
    }

    fn needs_receipts(&self) -> bool {
        self.list.is_some() || !self.removals.is_empty()
    }

    /// Takes off what `decision` holds. Answers whether it held any.
    fn met_by(&mut self, decision: &Decision) -> bool {
        let mut met = false;
        for leaf in decision.leaves() {
            met |= match &leaf.act {
                Act::Change(change) => {
                    let record = change.motion.record(leaf.root);
                    let is_it = self.changes.get(&record).is_some_and(|(version, motion)| {
                        *version == change.version && motion.hash() == change.motion.hash()
                    });
                    is_it && self.changes.remove(&record).is_some()
                }
                Act::List(change) => {
                    self.list.as_ref() == Some(&change.nodes) && self.list.take().is_some()
                }
                Act::Removal(removal) => self.removals.remove(&(leaf.root, removal.key)).is_some(),
                Act::Beside(_) | Act::Unknown(_) => false,
            };
        }
        self.place = false;
        met
    }
}

type Stated = (ReceiptStatement, Vec<StatedReceipts>);

/// What the voters stated, for the changes that need it.
#[derive(Default)]
struct Gathered {
    /// The decision that the receipts are stated above.
    above: Option<DecisionId>,
    receipts: BTreeMap<NodeId, Stated>,
    reads: BTreeMap<Root, BTreeMap<NodeId, SignedReads>>,
    /// Those for this list, after the one with this name.
    accepted_for: Option<(DecisionId, NodeList)>,
    /// The voters of that list that said another admission before it was wished
    /// for, and nothing since. The list may know better, so they are asked.
    doubted: BTreeSet<NodeId>,
    acceptances: BTreeMap<NodeId, Acceptance>,
}

/// One owner's sequence as this node tries to go on with it. It lives in
/// memory.
#[derive(Default)]
struct Trying {
    wishes: Wishes,
    gathered: Gathered,
    attempt: Option<Attempt>,
    /// What each node was asked for above which decision, so that it is asked
    /// once.
    asked: BTreeMap<NodeId, (DecisionId, Wants)>,
}

/// What this node keeps of each owner's sequence, and what it tries.
#[derive(Default)]
pub struct Deciding {
    pub voters: BTreeMap<PrincipalId, Voter>,
    tries: BTreeMap<PrincipalId, Trying>,
    /// The nodes that this one told that it is behind, since it learned
    /// anything last. It tells them again once it does, and then they send
    /// what they wait for.
    told_behind: BTreeMap<PrincipalId, BTreeSet<NodeId>>,
    /// The finished decisions that no entry is known to carry whole.
    uncarried: BTreeMap<DecisionId, Finished>,
    /// The way down from the end of a list that this node is behind.
    pub descents: BTreeMap<PrincipalId, Descent>,
    /// The admission that each node last said it has. What it accepted under
    /// another one counts no more (12). It is not stored, and neither is what a
    /// node accepted.
    admissions: BTreeMap<NodeId, Admission>,
    /// An entry showed this node that it was put back, and it told nobody of its
    /// new admission yet. Taking an entry sends nothing, so the next answer
    /// does.
    is_admission_untold: bool,
    /// Notes that the next commit takes along.
    with_next: Vec<Note>,
}

/// What a voter kept, as its journal has it.
pub struct Loaded {
    pub admission: Option<Admission>,
    finished: BTreeMap<PrincipalId, BTreeMap<u64, Finished>>,
    kept: Vec<(PrincipalId, Keeps, Vec<u8>)>,
    /// Which change follows each list.
    next: BTreeMap<DecisionId, DecisionId>,
    /// The changes of a list beside those.
    others: Vec<Finished>,
}

pub fn unreadable(malformed: impl std::fmt::Display) -> JournalError {
    JournalError(format!("what a voter kept: {malformed}"))
}

impl Loaded {
    /// Reads the notes of a journal but for the marks. A note that cannot be
    /// read stops the node: without it the node could vote against its own
    /// promise.
    pub fn from_notes(notes: Vec<Note>) -> Result<Self, JournalError> {
        let mut loaded = Self {
            admission: None,
            finished: BTreeMap::new(),
            kept: Vec::new(),
            next: BTreeMap::new(),
            others: Vec::new(),
        };
        for Note { name, value } in notes {
            if name == Admission::NAME {
                loaded.admission = Some(Admission::decode(&value).map_err(unreadable)?);
            } else if let Some((owner, place)) = Finished::place_of(&name).map_err(unreadable)? {
                let finished = Finished::decode(&value).map_err(unreadable)?;
                let decision = &finished.decision;
                if decision.list().is_some() {
                    loaded.next.insert(decision.under(), decision.id());
                }
                loaded
                    .finished
                    .entry(owner)
                    .or_default()
                    .insert(place, finished);
            } else if let Some(list) = NextList::of_name(&name).map_err(unreadable)? {
                let next = DecisionId::decode(&value).map_err(unreadable)?;
                loaded.next.entry(list).or_insert(next);
            } else if OtherList::is_name(&name) {
                let other = Finished::decode(&value).map_err(unreadable)?;
                loaded.others.push(other);
            } else {
                let (keeps, owner) = Keeps::of_name(&name)
                    .map_err(unreadable)?
                    .ok_or_else(|| unreadable("a note of another kind"))?;
                loaded.kept.push((owner, keeps, value));
            }
        }
        Ok(loaded)
    }

    /// Which change follows each list, as this node first held it.
    pub fn next_lists(&mut self) -> BTreeMap<DecisionId, DecisionId> {
        std::mem::take(&mut self.next)
    }

    /// Puts each line together over the foundings that `engine` holds.
    pub fn over(self, engine: &mut Engine) -> Result<Deciding, JournalError> {
        let mut deciding = Deciding::default();
        for other in self.others {
            let owner = other.decision.owner();
            engine.know_another(owner, other.decision.under(), other.decision.id());
        }
        for (owner, finished) in self.finished {
            let voter = deciding
                .voter(engine, owner)
                .ok_or_else(|| unreadable("the founding of an owner is gone"))?;
            let mut uncarried = Vec::new();
            for (place, finished) in finished {
                let follows = finished.decision.below() == voter.line.newest()
                    && voter.line.height().checked_add(1) == Some(place);
                if !follows {
                    return Err(unreadable("a finished decision is gone"));
                }
                voter.line.add(&finished.decision);
                if !is_carried(engine, &finished.decision) {
                    uncarried.push(finished);
                }
            }
            deciding.uncarried.extend(
                uncarried
                    .into_iter()
                    .map(|finished| (finished.decision.id(), finished)),
            );
        }
        for (owner, keeps, value) in self.kept {
            let voter = deciding
                .voter(engine, owner)
                .ok_or_else(|| unreadable("the founding of an owner is gone"))?;
            match keeps {
                Keeps::Round => {
                    voter.round = Some(OwnRound::decode(&value).map_err(unreadable)?);
                }
                Keeps::Vote => {
                    voter.vote = Some(KeptVote::decode(&value).map_err(unreadable)?);
                }
                Keeps::Statement => {
                    voter.statement = Some(DecisionId::decode(&value).map_err(unreadable)?);
                }
            }
        }
        Ok(deciding)
    }
}

/// Whether entries carry every change of `decision` that this build reads.
fn is_carried(engine: &Engine, decision: &Decision) -> bool {
    decision
        .leaves()
        .iter()
        .all(|leaf| is_leaf_carried(engine, decision.id(), leaf))
}

fn is_leaf_carried(engine: &Engine, decision: DecisionId, leaf: &Leaf) -> bool {
    match &leaf.act {
        Act::Unknown(_) => true,
        act => engine.carries(&leaf.root, &decision, act),
    }
}

impl Deciding {
    /// Notes that `node` said which admission it has.
    fn hears_admission_of(&mut self, owner: PrincipalId, node: NodeId) {
        if let Some(trying) = self.tries.get_mut(&owner) {
            trying.gathered.doubted.remove(&node);
        }
    }

    /// What this node keeps of `owner`. `None` while it lacks the founding.
    fn voter(&mut self, engine: &Engine, owner: PrincipalId) -> Option<&mut Voter> {
        Some(match self.voters.entry(owner) {
            MapEntry::Occupied(voter) => voter.into_mut(),
            MapEntry::Vacant(place) => {
                let nodes = engine.founding_list(&owner)?.clone();
                place.insert(Voter::new(Line::founded(owner, nodes)))
            }
        })
    }

    pub fn known(&self, owner: &PrincipalId) -> Option<&Voter> {
        self.voters.get(owner)
    }

    pub fn take_with_next(&mut self) -> Vec<Note> {
        std::mem::take(&mut self.with_next)
    }

    /// Takes back notes of a decision that came to nothing. What waits here for
    /// other owners says what this node signed, and has to be stored.
    fn take_back(&mut self, notes: &[Note]) {
        self.with_next.retain(|waits| !notes.contains(waits));
    }

    /// Whether this node was asked for a list on which `node` votes.
    pub fn wants_as_voter(&self, owner: &PrincipalId, node: &NodeId) -> bool {
        self.tries
            .get(owner)
            .and_then(|trying| trying.wishes.list.as_ref())
            .is_some_and(|nodes| nodes.voter(node).is_some())
    }
}

/// What a free proposer has for the next place.
enum Built {
    /// These changes.
    Leaves(Vec<Leaf>),
    /// It waits for statements, and asks for them here.
    Asking(Vec<(NodeId, Message)>),
    /// There is nothing to propose.
    Nothing,
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Asks the owner's voters to decide `motion` as `version` of its
    /// record. This node is one of them. The version is the one after what
    /// the caller last saw decided, so a change made against an older view
    /// is not decided.
    ///
    /// What an earlier proposer left half decided is finished first. The motion
    /// is then proposed for the next place, in the same round.
    ///
    /// For a level it first asks the voters what they read.
    ///
    /// The only voter of an owner decides at once and sends nothing.
    ///
    /// Calling it again is how a caller tries once more, in a higher round.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is not a voter of the root's owner, if
    /// it would not vote for the motion itself, if the motion is not in the
    /// shape of the root's level, or if the journal fails.
    pub fn decide(
        &mut self,
        root: Root,
        motion: Motion,
        version: RecordVersion,
    ) -> Result<Step, WriteError> {
        self.running()?;
        self.at_level(&root, &motion.ty)?;
        self.willing(&root, &motion)?;
        let owner = self.owner_or_refuse(&root)?;
        self.may_vote(owner)?;
        let record = motion.record(root);
        let last = self.last_of(owner, &record);
        if version <= last.version {
            return Ok(Outcome::NotNext { record, last }.into());
        }
        let wishes = &mut self.deciding.tries.entry(owner).or_default().wishes;
        let is_again = wishes.changes.insert(record, (version, motion)).is_some();
        self.pursue(owner, is_again)
    }

    /// Asks the voters of `owner` to make `nodes` its list. This node is one of
    /// them, and stays one or not.
    ///
    /// Every added voter has to accept, and so has a majority of the new
    /// voters. Then a majority of the voters in force states its receipts, and
    /// signs none until the place is finished.
    ///
    /// # Errors
    ///
    /// As [`Node::decide`].
    pub fn change_list(&mut self, owner: PrincipalId, nodes: NodeList) -> Result<Step, WriteError> {
        self.running()?;
        self.may_vote(owner)?;
        let wishes = &mut self.deciding.tries.entry(owner).or_default().wishes;
        let is_again = wishes.list.replace(nodes).is_some();
        self.pursue(owner, is_again)
    }

    /// Asks the voters to remove `key` under `root`. A removal comes before
    /// every other change that this node was asked for.
    ///
    /// The removal holds under every root of that owner, also under one that
    /// the key founds later. `removing` says what is left under `root`. Under
    /// each other root that this node or a voter knows work of the key in, what
    /// is finished stays.
    ///
    /// # Errors
    ///
    /// As [`Node::decide`].
    pub fn remove_key(
        &mut self,
        root: Root,
        key: PublicKey,
        removing: Removing,
    ) -> Result<Step, WriteError> {
        self.running()?;
        let owner = self.owner_or_refuse(&root)?;
        self.may_vote(owner)?;
        let wishes = &mut self.deciding.tries.entry(owner).or_default().wishes;
        let is_again = wishes.removals.insert((root, key), removing).is_some();
        self.pursue(owner, is_again)
    }

    /// As [`Node::change_list`] and [`Node::remove_key`] for several keys, in
    /// one decision. It is how a node leaves that is no longer trusted.
    ///
    /// # Errors
    ///
    /// As [`Node::decide`]. Refuses a root of another owner.
    pub fn change_list_removing(
        &mut self,
        owner: PrincipalId,
        nodes: NodeList,
        removals: impl IntoIterator<Item = (Root, PublicKey, Removing)>,
    ) -> Result<Step, WriteError> {
        self.running()?;
        self.may_vote(owner)?;
        let removals: Vec<_> = removals.into_iter().collect();
        for (root, ..) in &removals {
            if self.owner_or_refuse(root)? != owner {
                return Err(WriteError::Unbuildable("a root of another owner"));
            }
        }
        let wishes = &mut self.deciding.tries.entry(owner).or_default().wishes;
        let mut is_again = wishes.list.replace(nodes).is_some();
        for (root, key, removing) in removals {
            is_again |= wishes.removals.insert((root, key), removing).is_some();
        }
        self.pursue(owner, is_again)
    }

    /// Finishes the next place of `owner`, in a new round: with what an earlier
    /// proposer left half decided, with what this node was asked for, or with
    /// nothing when a voter waits for the place to sign receipts again.
    ///
    /// # Errors
    ///
    /// As [`Node::decide`].
    pub fn finish(&mut self, owner: PrincipalId) -> Result<Step, WriteError> {
        self.running()?;
        self.may_vote(owner)?;
        self.deciding.tries.entry(owner).or_default().wishes.place = true;
        self.pursue(owner, true)
    }

    /// Asks the other voters of `owner` for the decisions that this node lacks.
    ///
    /// A node calls it when it starts, and when an entry tells of a list that
    /// it does not hold as a voter. Nobody else may know that a new voter was
    /// never told that it is one.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn catch_up(&mut self, owner: PrincipalId) -> Result<Step, JournalError> {
        self.running()?;
        let id = self.identity.node;
        let Some(voter) = self.deciding.voter(&self.engine, owner) else {
            return Ok(Step::default());
        };
        let message = Message::Behind {
            owner,
            finished: voter.line.newest(),
            admission: self.admission,
        };
        // NOTE(ts): the entries may tell of a newer list than the line does.
        let known = self.engine.newest_list(&owner).map(|(_, nodes)| nodes);
        let to: BTreeSet<NodeId> = known
            .into_iter()
            .chain([voter.line.list().1])
            .flat_map(NodeList::members)
            .filter(|member| member.roles.votes() && member.node != id)
            .map(|member| member.node)
            .collect();
        self.deciding
            .told_behind
            .entry(owner)
            .or_default()
            .extend(to.iter().copied());
        Ok(Step {
            send: to.into_iter().map(|to| (to, message.clone())).collect(),
            outcomes: Vec::new(),
        })
    }

    /// Whether this node would ask for `motion` itself.
    ///
    /// It is asked of the node's own wish and of nothing else. What another
    /// voter proposes is judged by the proposal alone.
    ///
    /// # Errors
    ///
    /// Refuses a level that this build does not read, or does not state that
    /// it reads, and one below the level the node knows.
    pub fn willing(&self, root: &Root, motion: &Motion) -> Result<(), LevelRefused> {
        if self.failure.is_some() {
            return Err(LevelRefused::Stopped);
        }
        for (package, to) in motion.levels().iter().flat_map(Majors::get) {
            self.build.may_sign(package, *to)?;
            // NOTE(ts): a voter may hold the decision and not its entry yet.
            let owner = self.engine.owner(root).ok().map(|owner| owner.id);
            let decided = owner
                .and_then(|owner| self.deciding.known(&owner))
                .and_then(|voter| voter.line.level_of(root, package));
            let shown = self.levels.of(root, package).map(|at| at.level);
            if let Some(level) = decided.max(shown).filter(|level| to < level) {
                return Err(LevelRefused::NotARaise {
                    package: package.clone(),
                    level,
                });
            }
        }
        Ok(())
    }

    /// Takes a message about an owner's sequence from the node `from`, which
    /// the caller has authenticated.
    ///
    /// A message that is late, repeated, or of a round this node knows
    /// nothing of changes nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. The node is stopped then, as
    /// [`Node::failure`] says.
    pub fn answer(&mut self, from: NodeId, message: Message) -> Result<Step, WriteError> {
        self.running()?;
        let mut step = Step::default();
        if self.deciding.is_admission_untold {
            step.join(self.tell_admission()?);
            self.deciding.is_admission_untold = false;
        }
        step.join(self.reply(from, message)?);
        Ok(step)
    }

    fn reply(&mut self, from: NodeId, message: Message) -> Result<Step, WriteError> {
        let owner = message.owner();
        if self.deciding.voter(&self.engine, owner).is_none() {
            return Ok(Step::default());
        }
        // NOTE(ts): decisions prove themselves, so anybody may bring them.
        if let Message::Decisions { above, more, .. } = message {
            return self.told(owner, from, &above, more);
        }
        if let Message::Way {
            from: at, steps, ..
        } = message
        {
            return Ok(self.takes_the_way(owner, from, at, &steps));
        }
        if let Message::Leads { from: at, to, .. } = message {
            return Ok(self.shows_the_way(owner, from, at, to)?);
        }
        if let Message::Stated {
            finished,
            admission,
            said,
            ..
        } = message
        {
            // NOTE(ts): an acceptance may arrive after the word that its voter
            // was put back, so it is no newer word itself.
            self.deciding.hears_admission_of(owner, from);
            let heard = self.deciding.admissions.entry(from);
            if said.acceptance.is_some() {
                heard.or_insert(admission);
            } else {
                heard.insert_entry(admission);
            }
            return self.hears(owner, from, finished, said);
        }
        if let Message::Behind {
            finished,
            admission,
            ..
        } = message
        {
            self.deciding.hears_admission_of(owner, from);
            self.deciding.admissions.insert(from, admission);
            let mut step = Step::from(self.brings(owner, from, finished)?);
            // NOTE(ts): it holds what this node lacks. Two that lack what the
            // other holds would ask for ever, so each is asked once.
            let is_known = self
                .deciding
                .known(&owner)
                .is_none_or(|voter| voter.line.place_of(&finished).is_some());
            let told = self.deciding.told_behind.get(&owner);
            if !is_known && !told.is_some_and(|told| told.contains(&from)) {
                step.join(self.falls_behind(owner, from));
            }
            let wants_another = self
                .deciding
                .tries
                .get(&owner)
                .and_then(|trying| trying.wishes.list.as_ref()?.voter(&from))
                .is_some_and(|member| member.admission != admission);
            if wants_another {
                step.join(self.go_on(owner)?);
            }
            return Ok(step);
        }
        let Some(seat) = self.seat(owner) else {
            return Ok(Step::default());
        };
        if seat.voter.line.list().1.voter(&from).is_none() {
            // NOTE(ts): a voter that this node does not know yet may be of a
            // later list. So this node asks for what it lacks.
            return Ok(self.or_behind(owner, from, &message));
        }
        if let Some(mark) = seat.forgotten_answer(&message) {
            return Ok(self.forgot(mark)?);
        }
        match message {
            Message::Prepare { term, finished } => self.asked_to_promise(from, term, finished),
            Message::Propose(proposal) => self.asked_to_vote(from, &proposal),
            Message::Ask {
                finished, wants, ..
            } => self.asked_to_state(owner, from, finished, &wants),
            Message::Promised {
                term,
                promise,
                kept,
            } => self.takes_a_promise(owner, from, term, &promise, kept.map(|kept| *kept)),
            Message::Outranked { term, own } => Ok(self.lift(owner, from, &term, own)),
            Message::Voted {
                term,
                decision,
                vote,
            } => self.takes_a_vote(owner, from, term, decision, vote),
            Message::Lacks { head, after, .. } => {
                Ok(self.brings_entries(owner, from, head, after)?)
            }
            Message::Entries { head, entries, .. } => {
                self.takes_entries(owner, from, head, entries)
            }
            Message::Decisions { .. }
            | Message::Behind { .. }
            | Message::Stated { .. }
            | Message::Leads { .. }
            | Message::Way { .. } => Ok(Step::default()),
        }
    }

    fn takes_a_promise(
        &mut self,
        owner: PrincipalId,
        from: NodeId,
        term: Term,
        promise: &Promise,
        kept: Option<Decision>,
    ) -> Result<Step, WriteError> {
        let is_known = self
            .seat(owner)
            .is_some_and(|seat| seat.voter.line.place_of(&promise.finished).is_some());
        let mut step = Step::default();
        if !is_known {
            step.join(self.falls_behind(owner, from));
        }
        let (voters, tries) = (&self.deciding.voters, &mut self.deciding.tries);
        let Some((voter, attempt)) = voters
            .get(&owner)
            .zip(tries.get_mut(&owner).and_then(|one| one.attempt.as_mut()))
        else {
            return Ok(step);
        };
        if attempt.term != term {
            return Ok(self.lift(owner, from, &term, Some(term.round)));
        }
        if promise.voter == from && attempt.promised(&voter.line, promise, kept) {
            step.join(self.go_on(owner)?);
        }
        Ok(step)
    }

    fn takes_a_vote(
        &mut self,
        owner: PrincipalId,
        from: NodeId,
        term: Term,
        decision: DecisionId,
        vote: Vote,
    ) -> Result<Step, WriteError> {
        let (voters, tries) = (&self.deciding.voters, &mut self.deciding.tries);
        let finished = voters
            .get(&owner)
            .zip(tries.get_mut(&owner).and_then(|one| one.attempt.as_mut()))
            .filter(|(voter, attempt)| {
                attempt.term == term
                    && vote.voter == from
                    && attempt.proposal().is_some_and(|proposal| {
                        proposal.decision.id() == decision
                            && proposal.decision.below() == voter.line.newest()
                    })
            })
            .and_then(|(voter, attempt)| attempt.voted(&voter.line, vote));
        finished.map_or_else(
            || Ok(Step::default()),
            |finished| self.decided(owner, finished),
        )
    }

    /// Asks `from` for the decisions that `message` shows it to hold and that
    /// this node lacks.
    fn or_behind(&mut self, owner: PrincipalId, from: NodeId, message: &Message) -> Step {
        let shown = match message {
            Message::Prepare { finished, .. } | Message::Ask { finished, .. } => *finished,
            Message::Promised { promise, .. } => promise.finished,
            Message::Propose(proposal) => proposal.decision.below(),
            _ => return Step::default(),
        };
        let is_known = self
            .deciding
            .known(&owner)
            .is_none_or(|voter| voter.line.place_of(&shown).is_some());
        if is_known {
            Step::default()
        } else {
            self.falls_behind(owner, from)
        }
    }

    /// Says to `to` what the newest decision is that this node holds.
    pub(super) fn falls_behind(&mut self, owner: PrincipalId, to: NodeId) -> Step {
        let told = self.deciding.told_behind.entry(owner).or_default();
        told.insert(to);
        Step::sending(to, self.behind(owner))
    }

    fn behind(&self, owner: PrincipalId) -> Message {
        Message::Behind {
            owner,
            finished: self
                .deciding
                .known(&owner)
                .map_or_else(|| DecisionId::founding(&owner), |voter| voter.line.newest()),
            admission: self.admission,
        }
    }

    /// Takes note of a signature of its own that the journal does not count,
    /// and takes a new admission (20).
    pub(super) fn forgot(&mut self, mark: Marked) -> Result<Step, JournalError> {
        self.forgotten.get_or_insert(mark);
        self.renew_admission()?;
        self.deciding.tries.clear();
        let mut step = Step::from(Outcome::Forgotten(mark));
        step.join(self.tell_admission()?);
        Ok(step)
    }

    /// Tells the other voters of every owner the admission of this node. What it
    /// accepted before a new one counts no more once they hear of it.
    fn tell_admission(&mut self) -> Result<Step, JournalError> {
        let mut step = Step::default();
        let owners: Vec<_> = self.deciding.voters.keys().copied().collect();
        for owner in owners {
            step.join(self.catch_up(owner)?);
        }
        Ok(step)
    }

    /// Whether the entry `id` shows a vote of this node that its journal does
    /// not hold. One that is refused shows nothing.
    pub(super) fn look_for_forgotten(&mut self, id: &EntryId) -> Result<(), JournalError> {
        let Some(kept) = self.engine.kept(id) else {
            return Ok(());
        };
        let is_shown = kept.backing().is_some_and(|backing| {
            let mut votes = backing.proof.votes().iter();
            votes.any(|vote| vote.voter == self.identity.node)
        }) && self
            .engine
            .standing(id)
            .is_some_and(|standing| !matches!(standing.verdict, Verdict::Refused(_)));
        if !is_shown {
            return Ok(());
        }
        let Some((owner, decided)) = self
            .owner_of(&kept.root)?
            .and_then(|owner| Some((owner, kept.decided(owner)?)))
        else {
            return Ok(());
        };
        self.deciding.voter(&self.engine, owner);
        let forgotten = self
            .seat(owner)
            .and_then(|seat| seat.forgotten_behind(&decided));
        if let Some(mark) = forgotten {
            let _ = self.forgot(mark)?;
            self.deciding.is_admission_untold = true;
            // NOTE(ts): nobody sends what that says, so nobody was told.
            self.deciding.told_behind.clear();
        }
        Ok(())
    }

    /// The first signature of its own that this node was shown since it was
    /// opened, and that its journal did not count.
    #[must_use]
    pub const fn forgotten(&self) -> Option<Marked> {
        self.forgotten
    }

    /// What a list has to name so that this node may sign as a member of it.
    #[must_use]
    pub const fn admission(&self) -> Admission {
        self.admission
    }

    /// Takes a new admission, which no list names. A tool calls it once it put
    /// back an older copy of the journal. The node then signs nothing toward a
    /// decision and no receipt, but an acceptance of a list that names it.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails.
    pub fn renew_admission(&mut self) -> Result<Admission, JournalError> {
        self.running()?;
        let mut admission = Admission([0; 16]);
        self.env.entropy.fill(&mut admission.0);
        self.store(vec![Note {
            name: Admission::NAME.to_vec(),
            value: admission.encode(),
        }])?;
        self.admission = admission;
        Ok(admission)
    }

    /// Hears that the own round of `voter` is `own`. A voter behind this
    /// node's try is asked for the number after its own, since it promises no
    /// other. One that is not behind is why the try may fail.
    fn lift(&self, owner: PrincipalId, voter: NodeId, of: &Term, own: Option<Round>) -> Step {
        let Some(attempt) = self
            .deciding
            .tries
            .get(&owner)
            .and_then(|one| one.attempt.as_ref())
            .filter(|attempt| {
                attempt.term.list == of.list
                    && attempt.term.round.proposer == of.round.proposer
                    && attempt.term.round.number >= of.round.number
            })
        else {
            return Step::default();
        };
        let asked = attempt.term.round;
        let is_live = self
            .deciding
            .known(&owner)
            .is_some_and(|voter| attempt.is_live(voter));
        match own {
            Some(own) if own > asked => Outcome::Outranked(own).into(),
            // This node promised a later round itself, or the list changed.
            _ if !is_live => Step::default(),
            _ if !attempt.waits_for(&voter) => Step::default(),
            // It gave this promise already, and the promise was lost or is
            // still on its way.
            Some(own) if own == asked => Outcome::Outranked(own).into(),
            _ => {
                let number = own.map_or(0, |own| own.number).saturating_add(1);
                let term = Term {
                    round: Round {
                        number: number.min(asked.number),
                        ..asked
                    },
                    ..attempt.term
                };
                Step::sending(voter, self.prepare(owner, term))
            }
        }
    }

    fn prepare(&self, owner: PrincipalId, term: Term) -> Message {
        Message::Prepare {
            term,
            finished: self
                .deciding
                .known(&owner)
                .map_or_else(|| DecisionId::founding(&owner), |voter| voter.line.newest()),
        }
    }

    /// What this node votes with for `owner`. `None` while it does not know the
    /// owner.
    fn seat(&self, owner: PrincipalId) -> Option<Seat<'_, S>> {
        Some(Seat {
            voter: self.deciding.voters.get(&owner)?,
            node: self.identity.node,
            key: &self.identity.key,
            admission: self.admission,
            marks: &self.marks,
            chains: &self.engine,
        })
    }

    fn may_vote(&mut self, owner: PrincipalId) -> Result<(), WriteError> {
        self.deciding.voter(&self.engine, owner);
        self.seat(owner)
            .filter(Seat::votes)
            .map(|_| ())
            .ok_or(WriteError::NotAVoter)
    }

    fn last_of(&self, owner: PrincipalId, record: &RecordId) -> LastChange {
        self.deciding.known(&owner).map_or_else(
            || LastChange {
                decision: DecisionId::founding(&owner),
                version: RecordVersion(0),
            },
            |voter| voter.line.last_of(record),
        )
    }

    fn asked_to_promise(
        &mut self,
        from: NodeId,
        term: Term,
        finished: DecisionId,
    ) -> Result<Step, WriteError> {
        let owner = term.owner;
        let Some(seat) = self.seat(owner) else {
            return Ok(Step::default());
        };
        // NOTE(ts): the question is not signed, so only its proposer may ask.
        if term.round.proposer != from {
            return Ok(Step::default());
        }
        let line = &seat.voter.line;
        // NOTE(ts): a voter that lacks a decision takes it first. If its disk
        // was put back, the decision shows it what it forgot.
        if line.place_of(&finished).is_none() {
            return Ok(self.falls_behind(owner, from));
        }
        let mut step = Step::from(self.brings_only(owner, from, finished)?);
        if term.list != line.list().0 || !seat.votes() {
            return Ok(step);
        }
        match seat.promise(&term) {
            Err(own) => step.send.push((from, Message::Outranked { term, own })),
            Ok((own, promise)) => {
                let kept = seat
                    .voter
                    .kept()
                    .map(|kept| Box::new(kept.decision.clone()));
                self.keep(owner, Some(own), None)?;
                step.send.push((
                    from,
                    Message::Promised {
                        term,
                        promise,
                        kept,
                    },
                ));
            }
        }
        Ok(step)
    }

    fn asked_to_vote(
        &mut self,
        from: NodeId,
        proposal: &myko_entry::Proposal,
    ) -> Result<Step, WriteError> {
        let term = proposal.term;
        let owner = term.owner;
        let now = self.env.clock.now();
        let Some(seat) = self.seat(owner) else {
            return Ok(Step::default());
        };
        if term.round.proposer != from {
            return Ok(Step::default());
        }
        if let Some(mark) = seat.forgotten_in(proposal) {
            return Ok(self.forgot(mark)?);
        }
        match seat.vote(proposal, now) {
            Err(Unsigned::Outranked(own)) => Ok(Step::sending(
                from,
                Message::Outranked {
                    term,
                    own: Some(own),
                },
            )),
            Err(Unsigned::IsBehind) => Ok(self.falls_behind(owner, from)),
            Err(Unsigned::IsPast) => Ok(self
                .brings_only(owner, from, proposal.decision.below())?
                .into()),
            Err(Unsigned::MayNot) => Ok(Step::default()),
            Err(Unsigned::Lacks(head)) => Ok(self.asks_for_entries(owner, [from], head)),
            Err(Unsigned::Refused(why)) => Ok(Outcome::Refused(why).into()),
            Ok((own, kept, vote)) => {
                let decision = kept.decision.id();
                self.keep(owner, Some(own), Some(kept))?;
                Ok(Step::sending(
                    from,
                    Message::Voted {
                        term,
                        decision,
                        vote,
                    },
                ))
            }
        }
    }

    /// States what `from` asks for. What it states of its receipts stops them,
    /// so that is stored first.
    fn asked_to_state(
        &mut self,
        owner: PrincipalId,
        from: NodeId,
        finished: DecisionId,
        wants: &Wants,
    ) -> Result<Step, WriteError> {
        let Some(voter) = self.deciding.known(&owner) else {
            return Ok(Step::default());
        };
        if voter.line.place_of(&finished).is_none() {
            return Ok(self.falls_behind(owner, from));
        }
        if voter.line.newest() != finished {
            return Ok(self.brings_only(owner, from, finished)?.into());
        }
        let said = self.states(owner, wants);
        self.store(Vec::new())?;
        Ok(Step::sending(
            from,
            Message::Stated {
                owner,
                finished,
                admission: self.admission,
                said,
            },
        ))
    }

    /// What this node states for the next place of `owner`. The next commit
    /// stores that it did, and nothing of it is handed out before.
    fn states(&mut self, owner: PrincipalId, wants: &Wants) -> Said {
        let mut said = Said::default();
        let mut parts = Vec::new();
        let votes = self.seat(owner).is_some_and(|seat| seat.votes());
        if votes && let Some(roots) = &wants.receipts {
            parts = self.own_receipts(owner, roots);
        }
        let Some(seat) = self.seat(owner) else {
            return said;
        };
        let line = &seat.voter.line;
        let below = line.newest();
        if votes && wants.receipts.is_some() {
            let statement = ReceiptStatement::sign(
                owner,
                below,
                seat.node,
                &parts,
                seat.marks.next(),
                seat.key,
            );
            said.receipts = Some((statement, parts));
        }
        if votes {
            for (root, packages) in &wants.reads {
                if let Some(reads) = self.build.states(packages) {
                    let stated = SignedReads::sign(
                        &following(line, *root),
                        seat.node,
                        reads,
                        seat.marks.next(),
                        seat.key,
                    );
                    said.reads.push((*root, stated));
                }
            }
        }
        // NOTE(ts): asked of a node that need not be on the list in force, and
        // it is all that a voter with a new admission signs.
        if let Some(nodes) = &wants.accepts
            && line.unread().is_none()
            && let Some(member) = nodes.voter(&seat.node)
            && member.key == seat.key.public()
            && member.admission == seat.admission
        {
            said.acceptance = Some(Acceptance::sign(
                owner,
                line.list().0,
                nodes,
                member,
                seat.marks.next(),
                seat.key,
            ));
        }
        if said.receipts.is_some()
            && let Some(voter) = self.deciding.voters.get_mut(&owner)
        {
            voter.statement = Some(below);
            self.deciding.with_next.push(Note {
                name: Keeps::Statement.name(owner),
                value: below.encode(),
            });
        }
        said
    }

    /// The newest receipts of this node, for each of `roots` and for each root
    /// of `owner` that it signed any under.
    fn own_receipts(&mut self, owner: PrincipalId, roots: &BTreeSet<Root>) -> Vec<StatedReceipts> {
        let key = self.key();
        let all: BTreeSet<Root> = self
            .engine
            .roots_of_the_owner(&owner, &key)
            .into_iter()
            .filter(|root| {
                self.engine
                    .receipts_of(&ChainId::of(&key, root))
                    .0
                    .is_some()
            })
            .chain(roots.iter().copied())
            .collect();
        all.into_iter()
            .map(|root| {
                let (receipt, heads) = self.engine.receipts_of(&ChainId::of(&key, &root));
                StatedReceipts::new(self.salt(), root, receipt, heads)
            })
            .collect()
    }

    fn salt(&mut self) -> Salt {
        let mut salt = [0; 32];
        self.env.entropy.fill(&mut salt);
        Salt(salt)
    }

    /// Takes what `from` states for the place above `finished`.
    fn hears(
        &mut self,
        owner: PrincipalId,
        from: NodeId,
        finished: DecisionId,
        said: Said,
    ) -> Result<Step, WriteError> {
        let (Some(voter), Some(trying)) = (
            self.deciding.voters.get(&owner),
            self.deciding.tries.get_mut(&owner),
        ) else {
            return Ok(Step::default());
        };
        if voter.line.newest() != finished {
            return Ok(Step::default());
        }
        let outcomes = trying.take(&voter.line, from, said);
        let mut step = self.go_on(owner)?;
        step.outcomes.splice(0..0, outcomes);
        Ok(step)
    }

    /// Takes finished decisions from another node, each above the one before.
    /// With `more` that node has others above them.
    fn told(
        &mut self,
        owner: PrincipalId,
        from: NodeId,
        above: &[Finished],
        more: bool,
    ) -> Result<Step, WriteError> {
        let mut notes = Vec::new();
        let mut learned = Vec::new();
        let mut moves = Moves::new();
        let mut step = Step::default();
        for (at, finished) in above.iter().enumerate() {
            let after = above.get(at.saturating_add(1)..).unwrap_or_default();
            if let Err(instead) = self.follows(owner, from, finished, after)? {
                step.join(instead);
                break;
            }
            let Some(seat) = self.seat(owner) else {
                break;
            };
            // NOTE(ts): asked before the decision is taken, since from then on
            // its list may be another one. The votes are checked there.
            let forgotten = seat.forgotten_by(finished);
            let Some(voter) = self.deciding.voters.get_mut(&owner) else {
                break;
            };
            match voter.line.take(finished) {
                Ok(place) => {
                    notes.push(Note {
                        name: Finished::name(owner, place),
                        value: finished.encode(),
                    });
                    let decision = &finished.decision;
                    if decision.list().is_some() {
                        let (list, next) = (decision.under(), decision.id());
                        moves.extend(self.engine.follow_list(owner, list, next));
                        self.deciding.descents.remove(&owner);
                    }
                    learned.push(finished.clone());
                }
                Err(NotTaken::Held) => {}
                // NOTE(ts): it was told before it was told of the ones below.
                Err(NotTaken::AboveUnknown) => {
                    step.join(self.falls_behind(owner, from));
                    break;
                }
                Err(NotTaken::OtherLine | NotTaken::Unproved(_)) => break,
            }
            if let Some(mark) = forgotten {
                // NOTE(ts): what it took so far is stored with the new
                // admission, so memory is not ahead of the journal.
                self.deciding.with_next.append(&mut notes);
                step.join(self.forgot(mark)?);
            }
        }
        if learned.is_empty() {
            return Ok(step);
        }
        self.deciding.with_next.append(&mut notes);
        self.store_moves(moves)?;
        let mut others = Vec::new();
        for finished in learned {
            let id = finished.decision.id();
            if !is_carried(&self.engine, &finished.decision) {
                self.deciding.uncarried.insert(id, finished.clone());
            }
            let is_mine = self
                .deciding
                .tries
                .get_mut(&owner)
                .is_some_and(|trying| trying.wishes.met_by(&finished.decision));
            if is_mine {
                step.outcomes.push(Outcome::Decided {
                    finished: Box::new(finished),
                    entries: Vec::new(),
                });
            } else {
                others.push(id);
            }
        }
        if !others.is_empty() {
            step.outcomes.push(Outcome::Learned(others));
        }
        step.outcomes.extend(self.drop_overtaken(owner));
        if more {
            step.join(self.falls_behind(owner, from));
            return Ok(step);
        }
        let told = self.deciding.told_behind.remove(&owner);
        for to in told.into_iter().flatten() {
            step.send.push((to, self.behind(owner)));
        }
        step.join(self.go_on(owner)?);
        Ok(step)
    }

    /// Takes off the changes that name a version which is finished.
    fn drop_overtaken(&mut self, owner: PrincipalId) -> Vec<Outcome> {
        let (Some(voter), Some(trying)) = (
            self.deciding.voters.get(&owner),
            self.deciding.tries.get_mut(&owner),
        ) else {
            return Vec::new();
        };
        trying
            .wishes
            .changes
            .extract_if(.., |record, (version, _)| {
                *version <= voter.line.last_of(record).version
            })
            .map(|(record, _)| Outcome::NotNext {
                last: voter.line.last_of(&record),
                record,
            })
            .collect()
    }

    /// The decisions that `to` lacks. Once it lacks none, what this node still
    /// waits for from it. Not both at once: what came first of the two would
    /// have `to` ask again, for as long as the decisions are on their way. One
    /// that lacks some and may not have them would ask without end.
    fn brings(
        &self,
        owner: PrincipalId,
        to: NodeId,
        finished: DecisionId,
    ) -> Result<Vec<(NodeId, Message)>, JournalError> {
        let mut send: Vec<_> = self.brings_only(owner, to, finished)?.into_iter().collect();
        let (Some(trying), Some(voter)) =
            (self.deciding.tries.get(&owner), self.deciding.known(&owner))
        else {
            return Ok(send);
        };
        let newest = voter.line.newest();
        if newest != finished {
            return Ok(send);
        }
        let is_live = |attempt: &&Attempt| attempt.is_live(voter);
        if let Some(attempt) = trying.attempt.as_ref().filter(is_live) {
            if attempt.waits_for(&to) {
                send.push((to, self.prepare(owner, attempt.term)));
            } else if attempt.waits_for_vote(&to)
                && let Some(proposal) = attempt.proposal()
            {
                send.push((to, Message::Propose(Box::new(proposal.clone()))));
            }
        }
        if let Some((above, wants)) = trying.asked.get(&to)
            && newest == *above
        {
            send.push((
                to,
                Message::Ask {
                    owner,
                    finished: *above,
                    wants: wants.clone(),
                },
            ));
        }
        Ok(send)
    }

    fn finished_at(&self, owner: PrincipalId, place: u64) -> Result<Finished, JournalError> {
        Finished::decode(&self.finished_note(owner, place)?).map_err(unreadable)
    }

    /// Goes after what was asked for: in the round that this node has, or in a
    /// new one when it has none or when this `is_again` the same wish.
    fn pursue(&mut self, owner: PrincipalId, is_again: bool) -> Result<Step, WriteError> {
        let Some(voter) = self.deciding.voters.get(&owner) else {
            return Err(WriteError::NotAVoter);
        };
        let trying = self.deciding.tries.entry(owner).or_default();
        if is_again {
            // What was asked before may be lost.
            trying.asked.clear();
        }
        if let Some(attempt) = &mut trying.attempt {
            attempt.move_on(&voter.line);
            let serves = attempt.is_live(voter)
                && (attempt.may_propose(voter) || !is_again && attempt.proposal().is_none());
            let is_open = attempt.is_live(voter) && !is_again && attempt.proposal().is_some();
            if serves || is_open {
                return self.go_on(owner);
            }
        }
        self.begin(owner)
    }

    /// Opens a round above this node's own, and goes on. A node that votes
    /// alone needs none.
    fn begin(&mut self, owner: PrincipalId) -> Result<Step, WriteError> {
        let now = self.env.clock.now();
        let seat = self
            .seat(owner)
            .filter(Seat::votes)
            .ok_or(WriteError::NotAVoter)?;
        if seat.is_alone() {
            return self.go_on(owner);
        }
        let number = seat
            .voter
            .own_round()
            .map_or(0, |own| own.number)
            .checked_add(1)
            .ok_or(WriteError::RoundsUsedUp)?;
        let term = Term {
            owner,
            list: seat.voter.line.list().0,
            round: Round {
                number,
                proposer: seat.node,
            },
        };
        let (own, promise) = seat.promise(&term).map_err(|_| WriteError::RoundsUsedUp)?;
        let kept = seat.voter.kept().map(|kept| kept.decision.clone());
        let send = to_others(&seat, &self.prepare(owner, term));
        self.keep(owner, Some(own), None)?;
        self.deciding.tries.entry(owner).or_default().attempt =
            Some(Attempt::new(term, &promise, kept, now));
        let mut step = Step {
            send,
            outcomes: Vec::new(),
        };
        step.join(self.go_on(owner)?);
        Ok(step)
    }

    /// Does the next thing that can be done for what was asked: proposes, or
    /// asks for statements, or neither while it waits.
    pub(super) fn go_on(&mut self, owner: PrincipalId) -> Result<Step, WriteError> {
        let mut step = Step::default();
        let (Some(voter), Some(trying)) = (
            self.deciding.voters.get(&owner),
            self.deciding.tries.get_mut(&owner),
        ) else {
            return Ok(step);
        };
        if let Some(attempt) = &mut trying.attempt {
            attempt.move_on(&voter.line);
        }
        if trying.wishes.is_empty() {
            return Ok(step);
        }
        let Some(seat) = self.seat(owner).filter(Seat::votes) else {
            return Ok(step);
        };
        let is_alone = seat.is_alone();
        let attempt = self
            .deciding
            .tries
            .get(&owner)
            .and_then(|trying| trying.attempt.as_ref());
        let may_propose = attempt.is_some_and(|attempt| attempt.may_propose(seat.voter));
        if may_propose
            && let Some(attempt) = attempt
            && let Choice::Bound(decision) = attempt.choose(&seat.voter.line)
        {
            return self.propose(owner, decision);
        }
        let is_waiting = attempt.is_some_and(|attempt| attempt.proposal().is_some());
        if is_waiting && !is_alone {
            return Ok(step);
        }
        let leaves = match self.build(owner, &mut step.outcomes)? {
            Built::Leaves(leaves) => leaves,
            Built::Asking(send) => {
                step.send.extend(send);
                return Ok(step);
            }
            Built::Nothing => {
                let Some(voter) = self.deciding.known(&owner) else {
                    return Ok(step);
                };
                let is_wanted = self
                    .deciding
                    .tries
                    .get(&owner)
                    .is_some_and(|trying| trying.wishes.place);
                if !is_wanted {
                    return Ok(step);
                }
                // NOTE(ts): a voter that states its receipts waits for this
                // place, here or at another node. With several voters this
                // node cannot know that, so it finishes the place.
                if is_alone && !voter.is_stating() {
                    if let Some(trying) = self.deciding.tries.get_mut(&owner) {
                        trying.wishes.place = false;
                    }
                    step.outcomes.push(Outcome::Nothing);
                    return Ok(step);
                }
                Vec::new()
            }
        };
        if !is_alone && !may_propose {
            return Ok(step);
        }
        let seed = self.salt();
        let Some(voter) = self.deciding.known(&owner) else {
            return Ok(step);
        };
        let (list, _) = voter.line.list();
        let decision = Decision::new(owner, list, voter.line.newest(), seed, leaves).ok_or(
            WriteError::Unbuildable("a decision changes each thing once"),
        )?;
        let next = if is_alone {
            self.decide_alone(owner, decision)?
        } else {
            self.propose(owner, decision)?
        };
        step.join(next);
        Ok(step)
    }

    fn decide_alone(&mut self, owner: PrincipalId, decision: Decision) -> Result<Step, WriteError> {
        let Some(seat) = self.seat(owner) else {
            return Err(WriteError::NotAVoter);
        };
        let below = decision.below();
        match seat.decide_alone(decision) {
            Ok((finished, round)) => {
                // NOTE(ts): set before the decision is taken, since that may
                // begin a round of the next list, which has to stay.
                let note = round.map(|own| Note {
                    name: Keeps::Round.name(owner),
                    value: own.encode(),
                });
                self.deciding.with_next.extend(note.clone());
                let before = round.and_then(|own| {
                    let voter = self.deciding.voters.get_mut(&owner)?;
                    Some(voter.round.replace(own))
                });
                let decided = self.decided(owner, finished);
                if decided.is_err()
                    && let Some(before) = before
                    && let Some(voter) = self.deciding.voters.get_mut(&owner)
                    && voter.line.newest() == below
                {
                    voter.round = before;
                    self.deciding.take_back(note.as_slice());
                }
                decided
            }
            Err(refused) => {
                self.deciding.tries.remove(&owner);
                Err(refused.into())
            }
        }
    }

    /// Proposes `decision` in the round that a majority promised.
    fn propose(&mut self, owner: PrincipalId, decision: Decision) -> Result<Step, WriteError> {
        let now = self.env.clock.now();
        let (Some(voter), Some(trying)) = (
            self.deciding.voters.get(&owner),
            self.deciding.tries.get_mut(&owner),
        ) else {
            return Ok(Step::default());
        };
        let Some(attempt) = &mut trying.attempt else {
            return Ok(Step::default());
        };
        let seat = Seat {
            voter,
            node: self.identity.node,
            key: &self.identity.key,
            admission: self.admission,
            marks: &self.marks,
            chains: &self.engine,
        };
        match attempt.propose(&seat, decision, now) {
            Ok((kept, proposal)) => {
                let send = to_others(&seat, &Message::Propose(Box::new(proposal)));
                self.keep(owner, None, Some(kept))?;
                Ok(Step {
                    send,
                    outcomes: Vec::new(),
                })
            }
            Err(Unsigned::Outranked(own)) => Ok(Outcome::Outranked(own).into()),
            Err(Unsigned::Refused(refused)) => {
                self.deciding.tries.remove(&owner);
                Ok(Outcome::Refused(refused).into())
            }
            // NOTE(ts): this node is bound to a removal that another voter
            // voted for, and whoever did holds the entries.
            Err(Unsigned::Lacks(head)) => {
                let id = self.identity.node;
                let others = self.voters_of(owner).into_iter().filter(|to| *to != id);
                Ok(self.asks_for_entries(owner, others, head))
            }
            Err(Unsigned::IsPast | Unsigned::IsBehind | Unsigned::MayNot) => Ok(Step::default()),
        }
    }

    /// What this node would propose for the next place when it is free to
    /// choose. What it cannot have decided is told and dropped.
    fn build(
        &mut self,
        owner: PrincipalId,
        outcomes: &mut Vec<Outcome>,
    ) -> Result<Built, WriteError> {
        outcomes.extend(self.drop_overtaken(owner));
        let needs_receipts = self
            .deciding
            .tries
            .get(&owner)
            .is_some_and(|trying| trying.wishes.needs_receipts());
        if needs_receipts {
            self.build_with_receipts(owner, outcomes)
        } else {
            self.build_changes(owner, outcomes)
        }
    }

    /// The ordinary changes that can be next, and the levels that a majority
    /// says it reads.
    fn build_changes(
        &mut self,
        owner: PrincipalId,
        outcomes: &mut Vec<Outcome>,
    ) -> Result<Built, WriteError> {
        let is_alone = self
            .seat(owner)
            .is_some_and(|seat| seat.votes() && seat.is_alone());
        let mut reads = BTreeMap::new();
        let mut leaves = Vec::new();
        {
            let (Some(voter), Some(trying)) = (
                self.deciding.voters.get(&owner),
                self.deciding.tries.get_mut(&owner),
            ) else {
                return Ok(Built::Nothing);
            };
            let line = &voter.line;
            let nodes = line.list().1;
            // NOTE(ts): a promise may still show an open decision with the
            // version before the one that is wanted. So a version is too high
            // only for a proposer that is free.
            let is_free = is_alone
                || trying
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.may_propose(voter));
            let ahead: Vec<RecordId> = trying
                .wishes
                .changes
                .iter()
                .filter(|(record, (version, _))| {
                    line.last_of(record).version.next() != Some(*version)
                })
                .map(|(record, _)| record.clone())
                .collect();
            for record in ahead {
                if !is_free {
                    return Ok(Built::Nothing);
                }
                trying.wishes.changes.remove(&record);
                let last = line.last_of(&record);
                outcomes.push(Outcome::NotNext { record, last });
            }
            for (record, (version, motion)) in &trying.wishes.changes {
                let root = record.root();
                let mut motion = motion.clone();
                let follows = following(line, root);
                if let Some(levels) = motion.levels()
                    && motion.verify_ready(&follows, nodes).is_err()
                {
                    let stated = trying.gathered.reads.get(&root);
                    motion.ready = stated
                        .into_iter()
                        .flat_map(BTreeMap::values)
                        .filter(|stated| {
                            stated.reads.cover(&levels) && stated.is_signed(&follows, nodes)
                        })
                        .cloned()
                        .collect();
                    if motion.verify_ready(&follows, nodes).is_err() {
                        reads.insert(root, levels.get().keys().cloned().collect::<Vec<_>>());
                        continue;
                    }
                }
                for stated in &mut motion.ready {
                    *stated = stated.clone().sealed();
                }
                leaves.push(Leaf {
                    root,
                    last_in_root: line.last_in(&root),
                    act: Act::Change(Box::new(RecordChange {
                        last: line.last_of(record).decision,
                        version: *version,
                        motion,
                    })),
                });
            }
        }
        if !leaves.is_empty() {
            return Ok(Built::Leaves(leaves));
        }
        if reads.is_empty() {
            return Ok(Built::Nothing);
        }
        let wants = Wants {
            reads,
            ..Wants::default()
        };
        let to = self.voters_of(owner);
        self.gather(owner, &wants, to, outcomes)
    }

    fn voters_of(&self, owner: PrincipalId) -> Vec<NodeId> {
        self.deciding
            .known(&owner)
            .into_iter()
            .flat_map(|voter| voter.line.list().1.members())
            .filter(|member| member.roles.votes())
            .map(|member| member.node)
            .collect()
    }

    /// Asks each node of `to` for `wants`, but for those that said it or were
    /// asked. What this node states itself may be all that is needed, and then
    /// it builds again.
    fn gather(
        &mut self,
        owner: PrincipalId,
        wants: &Wants,
        to: Vec<NodeId>,
        outcomes: &mut Vec<Outcome>,
    ) -> Result<Built, WriteError> {
        let id = self.identity.node;
        let above = self
            .deciding
            .known(&owner)
            .map_or_else(|| DecisionId::founding(&owner), |voter| voter.line.newest());
        let asks_itself = to.contains(&id)
            && self
                .deciding
                .tries
                .get(&owner)
                .is_some_and(|trying| trying.asked.get(&id) != Some(&(above, wants.clone())));
        if asks_itself {
            if let Some(trying) = self.deciding.tries.get_mut(&owner) {
                trying.asked.insert(id, (above, wants.clone()));
            }
            // NOTE(ts): it leaves in a proposal or in an entry, and the
            // commit before that stores it.
            let said = self.states(owner, wants);
            if let (Some(voter), Some(trying)) = (
                self.deciding.voters.get(&owner),
                self.deciding.tries.get_mut(&owner),
            ) {
                outcomes.extend(trying.take(&voter.line, id, said));
            }
            match self.build(owner, outcomes)? {
                Built::Asking(send) if send.is_empty() => {}
                built => return Ok(built),
            }
        }
        let Some(trying) = self.deciding.tries.get_mut(&owner) else {
            return Ok(Built::Nothing);
        };
        let mut send = Vec::new();
        for to in to {
            let is_asked = trying.asked.get(&to) == Some(&(above, wants.clone()));
            if to == id || is_asked {
                continue;
            }
            trying.asked.insert(to, (above, wants.clone()));
            send.push((
                to,
                Message::Ask {
                    owner,
                    finished: above,
                    wants: wants.clone(),
                },
            ));
        }
        Ok(Built::Asking(send))
    }

    /// The change of the list and the removals, once the statements that they
    /// need are there. The acceptances come first, since a voter that stated
    /// its receipts signs none until the place is finished.
    fn build_with_receipts(
        &mut self,
        owner: PrincipalId,
        outcomes: &mut Vec<Outcome>,
    ) -> Result<Built, WriteError> {
        let id = self.identity.node;
        let mut wants = Wants::default();
        let mut to = self.voters_of(owner);
        let touched = self.touched(owner);
        {
            let (Some(voter), Some(trying)) = (
                self.deciding.voters.get(&owner),
                self.deciding.tries.get_mut(&owner),
            ) else {
                return Ok(Built::Nothing);
            };
            let line = &voter.line;
            let (list, old) = line.list();
            if trying.wishes.list.as_ref() == Some(old) {
                trying.wishes.list = None;
                outcomes.push(Outcome::Nothing);
                if !trying.wishes.needs_receipts() {
                    return Ok(Built::Nothing);
                }
            }
            if let Some(nodes) = &trying.wishes.list {
                if nodes.recovery() != old.recovery() {
                    trying.wishes.list = None;
                    outcomes.push(Outcome::Refused(
                        DecisionRefused::List(ListRefused::RecoveryKeys).into(),
                    ));
                    return Ok(Built::Nothing);
                }
                let gathered = &mut trying.gathered;
                let has_admission = |member: &Member| {
                    let now = if member.node == id {
                        Some(&self.admission)
                    } else {
                        self.deciding.admissions.get(&member.node)
                    };
                    now.is_none_or(|now| *now == member.admission)
                };
                if gathered.accepted_for.as_ref() != Some(&(list, nodes.clone())) {
                    gathered.accepted_for = Some((list, nodes.clone()));
                    gathered.acceptances.clear();
                    let others = nodes.members().iter().filter(|one| one.node != id);
                    let doubted = others.filter(|one| !has_admission(one));
                    gathered.doubted = doubted.map(|one| one.node).collect();
                }
                let may_have =
                    |one: &Member| has_admission(one) || gathered.doubted.contains(&one.node);
                if let Some(voter) = ListChange::left_out(old, nodes, may_have) {
                    trying.wishes.list = None;
                    gathered.accepted_for = None;
                    trying.asked.retain(|_, (_, wants)| wants.accepts.is_none());
                    outcomes.push(Outcome::Refused(
                        DecisionRefused::List(ListRefused::AdmissionReplaced(voter)).into(),
                    ));
                    return self.build(owner, outcomes);
                }
                gathered
                    .acceptances
                    .retain(|node, _| nodes.member(node).is_some_and(has_admission));
                let by: BTreeSet<NodeId> = gathered.acceptances.keys().copied().collect();
                if !ListChange::is_accepted(old, nodes, &by) {
                    wants.accepts = Some(nodes.clone());
                    to = nodes
                        .members()
                        .iter()
                        .filter(|member| member.roles.votes() && !by.contains(&member.node))
                        .map(|member| member.node)
                        .collect();
                }
            }
            if wants.accepts.is_none() {
                if trying.gathered.above != Some(line.newest()) {
                    trying.gathered.above = Some(line.newest());
                    trying.gathered.receipts.clear();
                }
                if is_majority(trying.gathered.receipts.len(), old.voters()) {
                    return self.build_receipted(owner, outcomes);
                }
                wants.receipts = Some(line.roots().copied().chain(touched).collect());
                to.retain(|voter| *voter == id || !trying.gathered.receipts.contains_key(voter));
            }
        }
        self.gather(owner, &wants, to, outcomes)
    }

    /// The roots that the wished removals and the wished list touch, as far as
    /// this node knows: each where a removed key has a chain, and each that a
    /// node founded that the new list does not name.
    fn touched(&self, owner: PrincipalId) -> BTreeSet<Root> {
        let Some(wishes) = self.deciding.tries.get(&owner).map(|one| &one.wishes) else {
            return BTreeSet::new();
        };
        let mut touched: BTreeSet<Root> = wishes
            .list
            .iter()
            .flat_map(|nodes| self.engine.founded_by_others(&owner, nodes))
            .collect();
        for (root, key) in wishes.removals.keys() {
            touched.extend([*root, Root::Principal(owner)]);
            touched.extend(self.engine.roots_of_the_owner(&owner, key));
        }
        touched
    }

    /// The parts of the wished removals: those asked for, and for each key one
    /// under every other root of the owner that it wrote under.
    fn removals(
        &self,
        owner: PrincipalId,
        wishes: &Wishes,
        stated: &BTreeMap<NodeId, Stated>,
    ) -> BTreeMap<(Root, PublicKey), Removing> {
        let mut all = wishes.removals.clone();
        let keys: BTreeSet<PublicKey> = wishes.removals.keys().map(|(_, key)| *key).collect();
        for key in keys {
            let receipted = stated
                .values()
                .flat_map(|(_, parts)| parts)
                .filter(|part| {
                    let chain = ChainId::of(&key, &part.root);
                    part.heads().iter().any(|head| head.chain == chain)
                })
                .map(|part| part.root);
            let roots = self
                .engine
                .roots_of_the_owner(&owner, &key)
                .into_iter()
                .chain([Root::Principal(owner)])
                .chain(receipted);
            for root in roots {
                all.entry((root, key)).or_insert(Removing::KeepsFinished);
            }
        }
        all
    }

    fn build_receipted(
        &mut self,
        owner: PrincipalId,
        outcomes: &mut Vec<Outcome>,
    ) -> Result<Built, WriteError> {
        let (Some(voter), Some(trying)) = (
            self.deciding.voters.get(&owner),
            self.deciding.tries.get(&owner),
        ) else {
            return Ok(Built::Nothing);
        };
        let line = &voter.line;
        let gathered = &trying.gathered;
        let mut leaves = Vec::new();
        let mut refused = None;
        for ((root, key), removing) in &self.removals(owner, &trying.wishes, &gathered.receipts) {
            match self.removal(line, &gathered.receipts, *root, *key, removing) {
                Ok(removal) => leaves.push(Leaf {
                    root: *root,
                    last_in_root: line.last_in(root),
                    act: Act::Removal(Box::new(removal)),
                }),
                Err(why) => refused = Some(((*root, *key), why)),
            }
        }
        if let Some(nodes) = &trying.wishes.list {
            let mut beside: BTreeMap<Root, Vec<(NodeId, StatedReceipts)>> = line
                .roots()
                .copied()
                .chain(self.engine.founded_by_others(&owner, nodes))
                .map(|root| (root, Vec::new()))
                .collect();
            for (voter, (_, parts)) in &gathered.receipts {
                for part in parts {
                    beside
                        .entry(part.root)
                        .or_default()
                        .push((*voter, part.clone()));
                }
            }
            let own = Root::Principal(owner);
            leaves.push(Leaf {
                root: own,
                last_in_root: line.last_in(&own),
                act: Act::List(Box::new(ListChange::new(
                    nodes.clone(),
                    gathered.acceptances.values().copied().collect(),
                    gathered
                        .receipts
                        .values()
                        .map(|(statement, _)| statement.clone())
                        .collect(),
                ))),
            });
            leaves.extend(beside.into_iter().map(|(root, stated)| Leaf {
                root,
                last_in_root: line.last_in(&root),
                act: Act::Beside(Beside::new(stated)),
            }));
        }
        if let Some((removal, why)) = refused {
            // NOTE(ts): a change of the list that removes a key is one thing.
            // Without the removal it would leave the key in force.
            if let Some(trying) = self.deciding.tries.get_mut(&owner) {
                let (_, key) = removal;
                trying.wishes.removals.retain(|(_, other), _| *other != key);
                trying.wishes.list = None;
            }
            outcomes.push(Outcome::Refused(DecisionRefused::Removal(why).into()));
            return self.build(owner, outcomes);
        }
        Ok(Built::Leaves(leaves))
    }

    /// The removal of `key` under `root` with the receipts that were stated.
    fn removal(
        &self,
        line: &Line,
        stated: &BTreeMap<NodeId, Stated>,
        root: Root,
        key: PublicKey,
        removing: &Removing,
    ) -> Result<KeyRemoval, RemovalRefused> {
        let chain = ChainId::of(&key, &root);
        let shown: Vec<(ReceiptStatement, StatedReceipts)> = stated
            .values()
            .filter_map(|(statement, parts)| {
                let part = parts.iter().find(|part| part.root == root)?;
                Some((statement.clone(), part.clone()))
            })
            .collect();
        let receipted: BTreeSet<ChainHead> = shown
            .iter()
            .flat_map(|(_, part)| part.heads())
            .copied()
            .chain(line.bound_in(&chain))
            .filter(|head| head.chain == chain)
            .collect();
        let (cut, last) = match removing {
            Removing::KeepsFinished => {
                let mut last = BTreeSet::new();
                let whole = self
                    .engine
                    .fork_point(&chain)
                    .is_none()
                    .then(|| self.engine.tip(&chain))
                    .flatten();
                for head in receipted.iter().copied().chain(whole) {
                    if self.engine.linked_at(&head).is_none() {
                        return Err(RemovalRefused::EntriesMissing(head));
                    }
                    self.engine.go_on_to(&mut last, head);
                }
                (Cut::KeepsFinished, last.into_iter().collect())
            }
            Removing::Here(last) => {
                let left_out = receipted
                    .iter()
                    .filter(|head| {
                        !last
                            .iter()
                            .any(|last| self.engine.leads_to(last, head) == Some(true))
                    })
                    .copied()
                    .collect();
                (Cut::Here(left_out), last.clone())
            }
        };
        if let Some(last) = last
            .iter()
            .find(|last| self.engine.linked_at(last).is_none())
        {
            return Err(RemovalRefused::EntriesMissing(*last));
        }
        Ok(KeyRemoval::new(key, cut, last, shown))
    }

    /// Whether something is wished for, no round of this node is live, and other
    /// voters are there to ask. Only a change of the list ends the round of a
    /// proposer that just finished a place, and nobody contends for the new one
    /// yet.
    fn can_begin(&self, owner: PrincipalId) -> bool {
        let voter = self.deciding.voters.get(&owner);
        let is_live = |attempt: &Attempt| voter.is_some_and(|voter| attempt.is_live(voter));
        let waits = self.deciding.tries.get(&owner).is_some_and(|trying| {
            !trying.wishes.is_empty() && !trying.attempt.as_ref().is_some_and(is_live)
        });
        waits
            && self
                .seat(owner)
                .is_some_and(|seat| seat.votes() && !seat.is_alone())
    }

    /// Takes a decision that this node's votes finished: into its line, its
    /// journal and entries, and to the other voters. Then it goes on to what
    /// else it was asked for.
    fn decided(&mut self, owner: PrincipalId, finished: Finished) -> Result<Step, WriteError> {
        let decision = finished.decision.clone();
        let Some(voter) = self.deciding.voters.get(&owner) else {
            return Ok(Step::default());
        };
        let line = &voter.line;
        let list = line.list().0;
        if decision.list().is_some()
            && let Some(held) = self.engine.next_list(&list)
            && held != decision.id()
        {
            // NOTE(ts): the list ended with another change. This node learned
            // that after it voted.
            self.deciding.tries.remove(&owner);
            return Ok(self.holds_another(owner, list, &finished)?);
        }
        let was_alone = line.list().1.voters() == 1;
        let place = line.height().saturating_add(1);
        let id = self.identity.node;
        let mut to: BTreeSet<NodeId> = self.voters_of(owner).into_iter().collect();
        let note = Note {
            name: Finished::name(owner, place),
            value: finished.encode(),
        };
        self.deciding.with_next.push(note.clone());
        // NOTE(ts): the first entry is stored with the decision, so a sole
        // voter's change is one commit.
        let has_its_list = self
            .engine
            .newest_list(&owner)
            .is_some_and(|(named, _)| named == list);
        let (entries, refused) = self.carry_leaves(&finished)?;
        // NOTE(ts): the entry of a new list may come after the decision, and so
        // may that of a removal which this one waits for. The voter decides all
        // the same, and `carry` writes the entries later.
        let is_on_the_line = |on: &DecisionId| {
            let voter = self.deciding.voters.get(&owner);
            voter.is_some_and(|voter| voter.line.place_of(on).is_some())
        };
        let can_wait = |error: &WriteError| match error {
            WriteError::NotAccepted(Verdict::Held) => true,
            WriteError::NotAccepted(Verdict::Pending(Awaiting::Decisions(on))) => {
                is_on_the_line(on)
            }
            _ => false,
        };
        if was_alone
            && has_its_list
            && entries.is_empty()
            && let Some(error) = refused.filter(|error| !can_wait(error))
        {
            // NOTE(ts): nobody else holds what a sole voter signed, so it
            // decided nothing yet. A fork of its own chain does not stop it.
            self.deciding.take_back(&[note]);
            self.deciding.tries.remove(&owner);
            return Err(error);
        }
        let moves = if decision.list().is_some() {
            self.engine.follow_list(owner, list, decision.id())
        } else {
            Moves::new()
        };
        self.store_moves(moves)?;
        let mut is_mine = false;
        if let Some(voter) = self.deciding.voters.get_mut(&owner) {
            voter.line.add(&decision);
        }
        if let Some(trying) = self.deciding.tries.get_mut(&owner) {
            is_mine = trying.wishes.met_by(&decision);
        }
        if !is_carried(&self.engine, &decision) {
            self.deciding
                .uncarried
                .insert(decision.id(), finished.clone());
        }
        to.extend(self.voters_of(owner));
        let mut step = Step {
            send: to
                .into_iter()
                .filter(|to| *to != id)
                .map(|to| {
                    let above = vec![finished.clone()];
                    let more = false;
                    (to, Message::Decisions { owner, above, more })
                })
                .collect(),
            outcomes: vec![Outcome::Decided {
                finished: Box::new(finished),
                entries,
            }],
        };
        step.outcomes.extend(self.drop_overtaken(owner));
        let begins = (is_mine || decision.list().is_some()) && self.can_begin(owner);
        step.join(if begins {
            self.begin(owner)?
        } else {
            self.go_on(owner)?
        });
        Ok(step)
    }

    /// Writes an entry for each change of `finished` that none carries yet. One
    /// that this node may not write is left out, and the first reason is told.
    fn carry_leaves(
        &mut self,
        finished: &Finished,
    ) -> Result<(Vec<Entry>, Option<WriteError>), JournalError> {
        let owner = finished.decision.owner();
        let id = finished.decision.id();
        let mut entries = Vec::new();
        let mut refused = None;
        // NOTE(ts): a new list comes last. A reader that has it first would hold
        // back what is under each root until the part for that root arrives.
        let mut shown = finished.decision.shown(&finished.proof);
        shown.sort_by_key(|(leaf, _)| matches!(leaf.act, Act::List(_)));
        for (leaf, backing) in shown {
            if is_leaf_carried(&self.engine, id, &leaf) {
                continue;
            }
            match self.carry_leaf(owner, leaf, backing) {
                Ok(entry) => entries.push(entry),
                Err(WriteError::Journal(error)) => return Err(error),
                // NOTE(ts): the voters decided, whether or not this node can
                // say so in its own chain.
                Err(error) => {
                    refused.get_or_insert(error);
                }
            }
        }
        Ok((entries, refused))
    }

    fn carry_leaf(
        &mut self,
        owner: PrincipalId,
        leaf: Leaf,
        backing: Backing,
    ) -> Result<Entry, WriteError> {
        let root = leaf.root;
        let change = match leaf.act {
            Act::Change(change) => *change,
            act => {
                let decided = Decided {
                    owner,
                    leaf: Leaf { act, ..leaf },
                    backing,
                };
                return self.append(&Target::Under(root), &Content::Decided(Box::new(decided)));
            }
        };
        let strict = Box::new(Strict {
            last_in_root: leaf.last_in_root,
            last: change.last,
            version: change.version,
            backing,
        });
        let motion = change.motion;
        let acting = self.for_owner(&root)?;
        let group = self.group();
        let authority = if motion.levels().is_some() {
            Authority::Level {
                decision: strict,
                ready: motion.ready,
            }
        } else {
            Authority::Strict(strict)
        };
        let draft = Draft {
            ty: motion.ty,
            subject: motion.subject,
            edit: motion.edit,
            authority,
        };
        self.change(root, acting, draft, group, None)
    }

    /// The finished decisions that entries do not carry whole, as far as this
    /// node knows. Until one does, nobody but the voters knows of them. The
    /// proposer writes the entries itself, so one that stays here for long was
    /// finished by a node that is gone, and [`Node::carry`] writes them. They
    /// come in the order they were decided in, which is the one to carry them
    /// in: the right to write one may rest on the list that one before it made.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn uncarried(&mut self) -> Result<Vec<DecisionId>, JournalError> {
        self.running()?;
        let engine = &self.engine;
        self.deciding
            .uncarried
            .retain(|_, finished| !is_carried(engine, &finished.decision));
        let place = |finished: &Finished| {
            let owner = finished.decision.owner();
            let voter = self.deciding.known(&owner);
            let place = voter.and_then(|voter| voter.line.place_of(&finished.decision.id()));
            (owner, place)
        };
        let mut uncarried: Vec<_> = self.deciding.uncarried.values().collect();
        uncarried.sort_by_key(|finished| place(finished));
        Ok(uncarried
            .into_iter()
            .map(|finished| finished.decision.id())
            .collect())
    }

    /// Writes the entries that carry `decision`, one for each change that none
    /// carries yet, so that every holder of a root learns of it.
    ///
    /// # Errors
    ///
    /// As [`Node::write`]. Answers no entry for a decision that this node does
    /// not hold.
    pub fn carry(&mut self, decision: &DecisionId) -> Result<Vec<Entry>, WriteError> {
        self.running()?;
        let Some(finished) = self.deciding.uncarried.get(decision).cloned() else {
            return Ok(Vec::new());
        };
        match self.carry_leaves(&finished)? {
            (entries, Some(error)) if entries.is_empty() => Err(error),
            (entries, _) => Ok(entries),
        }
    }

    /// The last finished change of `record` that this node knows of. The next
    /// change is decided at the version after it. The founding at version 0
    /// when there is none.
    ///
    /// # Errors
    ///
    /// Returns an error if this node does not know the owner of the root, and
    /// the journal's error once it has failed.
    pub fn last_change(&mut self, record: &RecordId) -> Result<LastChange, WriteError> {
        self.running()?;
        let owner = self.owner_or_refuse(&record.root())?;
        self.deciding.voter(&self.engine, owner);
        Ok(self.last_of(owner, record))
    }

    /// The newest finished decision of `owner` that this node holds as a
    /// voter, and the name of the list in force. The founding is both when
    /// there is none.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn newest_decision(
        &self,
        owner: PrincipalId,
    ) -> Result<(DecisionId, DecisionId), JournalError> {
        self.running()?;
        let founding = DecisionId::founding(&owner);
        Ok(self
            .deciding
            .known(&owner)
            .map_or((founding, founding), |voter| {
                (voter.line.newest(), voter.line.list().0)
            }))
    }

    /// The list that is in force for the next decision of `owner`, as far as
    /// this node knows as a voter.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn list_of(&self, owner: PrincipalId) -> Result<Option<NodeList>, JournalError> {
        self.running()?;
        Ok(self
            .deciding
            .known(&owner)
            .map(|voter| voter.line.list().1)
            .or_else(|| self.engine.founding_list(&owner))
            .cloned())
    }

    /// The finished decision with this name, from the journal. `None` when this
    /// node does not hold it as a voter.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn finished(
        &self,
        owner: PrincipalId,
        decision: &DecisionId,
    ) -> Result<Option<Finished>, JournalError> {
        self.running()?;
        self.deciding
            .known(&owner)
            .and_then(|voter| voter.line.place_of(decision))
            .filter(|place| *place > 0)
            .map(|place| self.finished_at(owner, place))
            .transpose()
    }

    /// Every owner whose next place this node voted for, stated its receipts
    /// for, or was asked for something in, with whom it waits for. An operator
    /// reads it. It stands after a restart, but for what this node was asked
    /// for and the answers it had.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn waiting(&self) -> Result<Vec<Waiting>, JournalError> {
        self.running()?;
        Ok(self
            .deciding
            .voters
            .iter()
            .filter_map(|(owner, voter)| self.waits(*owner, voter))
            .collect())
    }

    fn waits(&self, owner: PrincipalId, voter: &Voter) -> Option<Waiting> {
        let trying = self.deciding.tries.get(&owner);
        let wishes = trying.map(|trying| &trying.wishes);
        let attempt = trying
            .and_then(|trying| trying.attempt.as_ref())
            .filter(|attempt| attempt.is_live(voter));
        let kept = voter.kept();
        let is_stating = voter.is_stating();
        if kept.is_none() && !is_stating && wishes.is_none_or(Wishes::is_empty) {
            return None;
        }
        let mut answered = attempt.map(Attempt::answered).unwrap_or_default();
        if !answered.contains(&self.identity.node) {
            answered.push(self.identity.node);
        }
        if let Some(trying) = trying
            && attempt.is_none_or(|attempt| attempt.proposal().is_none())
        {
            answered.retain(|node| {
                trying
                    .asked
                    .get(node)
                    .is_none_or(|(_, wants)| trying.has(wants, node))
            });
        }
        let missing = self
            .voters_of(owner)
            .into_iter()
            .filter(|node| !answered.contains(node))
            .collect();
        Some(Waiting {
            owner,
            below: voter.line.newest(),
            voted: kept.map(|kept| kept.decision.clone()),
            wanted: wishes
                .into_iter()
                .flat_map(|wishes| wishes.changes.keys())
                .cloned()
                .collect(),
            round: voter.own_round(),
            since: kept
                .map(|kept| kept.since)
                .or_else(|| attempt.map(|attempt| attempt.since))
                .unwrap_or_else(|| self.env.clock.now()),
            is_stating,
            answered,
            missing,
        })
    }

    /// Stores what this node must keep before it answers. Nothing that rests
    /// on it is handed out before this returns.
    fn keep(
        &mut self,
        owner: PrincipalId,
        round: Option<OwnRound>,
        vote: Option<KeptVote>,
    ) -> Result<(), JournalError> {
        let Some(voter) = self.deciding.voters.get(&owner) else {
            return Ok(());
        };
        // NOTE(ts): a proposal that comes again is signed again, and that
        // moves nothing but the count.
        let round = round.filter(|round| voter.round != Some(*round));
        let vote = vote.filter(|vote| voter.vote.as_ref() != Some(vote));
        let mut notes = Vec::new();
        if let Some(round) = &round {
            notes.push(Note {
                name: Keeps::Round.name(owner),
                value: round.encode(),
            });
        }
        if let Some(vote) = &vote {
            notes.push(Note {
                name: Keeps::Vote.name(owner),
                value: vote.encode(),
            });
        }
        self.store(notes)?;
        if let Some(voter) = self.deciding.voters.get_mut(&owner) {
            voter.round = round.or(voter.round);
            if vote.is_some() {
                voter.vote = vote;
            }
        }
        Ok(())
    }

    /// Commits `notes` with those that wait for a commit and the count of what
    /// this node signed, when any is not in the journal yet.
    pub(super) fn store(&mut self, notes: Vec<Note>) -> Result<(), JournalError> {
        self.deciding.with_next.extend(notes);
        self.store_moves(Moves::new())
    }

    /// As [`Node::store`], with the entries that a decision moved.
    fn store_moves(&mut self, moves: Moves) -> Result<(), JournalError> {
        let stored = self.commit(None, moves, Takes::Decisions);
        self.or_stop(stored)
    }
}

impl Trying {
    /// Whether `node` said all of `wants`. One that reads less than a level
    /// that this node wants did not.
    fn has(&self, wants: &Wants, node: &NodeId) -> bool {
        let gathered = &self.gathered;
        let reads = |root: &Root| {
            let stated = gathered.reads.get(root).and_then(|by| by.get(node));
            stated.is_some_and(|stated| {
                self.wishes
                    .changes
                    .iter()
                    .filter(|(record, _)| record.root() == *root)
                    .filter_map(|(_, (_, motion))| motion.levels())
                    .all(|levels| stated.reads.cover(&levels))
            })
        };
        (wants.receipts.is_none() || gathered.receipts.contains_key(node))
            && (wants.accepts.is_none() || gathered.acceptances.contains_key(node))
            && wants.reads.keys().all(reads)
    }

    /// Takes what `from` stated for the place above the newest decision of
    /// `line`. What is not signed by it, or not asked for, is left out.
    fn take(&mut self, line: &Line, from: NodeId, said: Said) -> Vec<Outcome> {
        let mut outcomes = Vec::new();
        let (list, nodes) = line.list();
        let owner = line.owner();
        if let Some((statement, parts)) = said.receipts
            && statement.voter == from
            && self.gathered.above == Some(line.newest())
            && nodes
                .voter(&from)
                .is_some_and(|member| statement.is_signed(owner, line.newest(), &member.key))
            && parts.iter().all(|part| statement.says(part))
        {
            self.gathered.receipts.insert(from, (statement, parts));
        }
        if let Some(accepted) = said.acceptance
            && accepted.voter == from
            && let Some((after, wanted)) = &self.gathered.accepted_for
            && *after == list
            && accepted.is_signed(owner, list, wanted)
        {
            self.gathered.acceptances.insert(from, accepted);
        }
        let wanted = self
            .asked
            .get(&from)
            .map(|(_, wants)| wants.reads.clone())
            .unwrap_or_default();
        let mut stated: BTreeMap<Root, SignedReads> = said.reads.into_iter().collect();
        for root in wanted.keys() {
            let levels = self
                .wishes
                .changes
                .iter()
                .filter(|(record, _)| record.root() == *root)
                .find_map(|(_, (_, motion))| motion.levels());
            let Some(levels) = levels else {
                continue;
            };
            match stated.remove(root) {
                Some(stated)
                    if stated.voter == from
                        && stated.reads.cover(&levels)
                        && stated.is_signed(&following(line, *root), nodes) =>
                {
                    self.gathered
                        .reads
                        .entry(*root)
                        .or_default()
                        .insert(from, stated);
                }
                // NOTE(ts): this is a word to the caller, and nothing rests on
                // it. So it does not say whether the signature held.
                stated => outcomes.push(Outcome::NotReady {
                    root: *root,
                    voter: from,
                    reads: stated.map(|stated| stated.reads),
                }),
            }
        }
        outcomes
    }
}

/// What a statement of readiness under `root` names: the decision that set the
/// level there last.
fn following(line: &Line, root: Root) -> Following {
    let (ty, subject) = Control::levels();
    Following {
        owner: line.owner(),
        root,
        last: line.last_of(&RecordId::new(root, &ty, &subject)).decision,
    }
}

fn to_others<S>(seat: &Seat<'_, S>, message: &Message) -> Vec<(NodeId, Message)> {
    seat.voter
        .line
        .list()
        .1
        .members()
        .iter()
        .filter(|member| member.roles.votes() && member.node != seat.node)
        .map(|member| (member.node, message.clone()))
        .collect()
}

impl Step {
    pub fn sending(to: NodeId, message: Message) -> Self {
        Self {
            send: vec![(to, message)],
            outcomes: Vec::new(),
        }
    }

    pub fn join(&mut self, other: Self) {
        self.send.extend(other.send);
        self.outcomes.extend(other.outcomes);
    }
}

impl From<Outcome> for Step {
    fn from(outcome: Outcome) -> Self {
        Self {
            send: Vec::new(),
            outcomes: vec![outcome],
        }
    }
}

impl<T: IntoIterator<Item = (NodeId, Message)>> From<T> for Step {
    fn from(send: T) -> Self {
        Self {
            send: send.into_iter().collect(),
            outcomes: Vec::new(),
        }
    }
}
