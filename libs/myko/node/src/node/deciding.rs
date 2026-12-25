//! The node as a voter and as a proposer.
//!
//! The rules are in [`crate::strict`]. Here is what they run on: what this
//! node keeps of each record, the tries it has open, its journal, and the
//! entry that carries a decision once there is one.
//!
//! Every answer is made in one order. The rules say what the node must keep,
//! the journal stores it, and then the message is handed back to be sent.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    Authority, Content, Control, Declined, Entry, EntryId, Finished, Following, ListVersion,
    Majors, Mark, Memory, Message, Motion, NodeId, OwnRound, Proposal, RecordId, RecordVersion,
    Root, Round, SignedReads, Signer, Term, WallTime,
};
use myko_journal::{Journal, JournalError, Note, NoteEdit};

use super::{Draft, Node, WriteError};
use crate::{
    level::{Build, LevelRefused},
    marks::Marks,
    standing::{Body, engine::Engine},
    strict::{Attempt, Choice, ProposalRefused, Seat, Unsigned, newer, next},
    verdict::Verdict,
};

/// What came of one call: the messages to send, and what the caller learned.
/// Everything a message says is durable already.
#[derive(Debug, Default)]
#[must_use]
pub struct Step {
    pub send: Vec<(NodeId, Message)>,
    pub outcome: Option<Outcome>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// This version is decided. It holds the motion that was asked for, or
    /// one that an earlier proposer left half decided. The entry carries it.
    ///
    /// There is none when this node's own chain is forked. The node keeps the
    /// finished version then, and another node carries it with
    /// [`Node::carry`]. There is none either when an entry that this node
    /// holds carries this version or a later one already.
    Decided {
        finished: Box<Finished>,
        entry: Option<Box<Entry>>,
    },
    /// Nothing was put to the vote, since the version asked for is not the
    /// next one. This is the newest finished one.
    NotNext(Option<Box<Finished>>),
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
        voter: NodeId,
        reads: Option<Majors>,
    },
    /// The proposal breaks a rule. This node signed nothing for it.
    Refused(ProposalRefused),
    /// The message shows a signature of this node that its journal does not
    /// count. The node was put back to an older copy of its disk, or another
    /// one runs with its key. It took nothing from the message, and
    /// [`Node::forgotten`] says so until it is opened again.
    Forgotten(Mark),
}

/// A version that is not decided as far as this node knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub record: RecordId,
    pub version: RecordVersion,
    /// `None` when this node tries only to finish what others began.
    pub motion: Option<Motion>,
    /// The round this node last took part in for the version. Its proposer
    /// is the one that could finish it without a new round.
    pub round: Round,
    pub since: WallTime,
    /// The voters this node knows to have given all it asked for in the
    /// round. For a level that is a promise, and that they read it.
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

/// What the node keeps of each record it voted on, and the tries it has open.
#[derive(Default)]
pub struct Deciding {
    memories: BTreeMap<RecordId, Memory>,
    attempts: BTreeMap<RecordId, Attempt>,
}

impl Deciding {
    /// Reads what the node kept as a voter. A note that cannot be read stops
    /// the node: without it the node could vote against its own promise.
    pub fn load(notes: Vec<Note>) -> Result<Self, JournalError> {
        let unreadable = |malformed| JournalError(format!("what a voter kept: {malformed}"));
        let mut memories = BTreeMap::new();
        let mut rounds = Vec::new();
        for Note { name, value } in notes {
            if let Ok(record) = RecordId::round_from_bytes(&name) {
                rounds.push((record, OwnRound::decode(&value).map_err(unreadable)?));
            } else {
                memories.insert(
                    RecordId::from_bytes(&name).map_err(unreadable)?,
                    Memory::decode(&value).map_err(unreadable)?,
                );
            }
        }
        for (record, own) in rounds {
            let memory: &mut Memory = memories.entry(record).or_default();
            memory.promised = memory.promised.max(Some(own));
        }
        Ok(Self {
            memories,
            attempts: BTreeMap::new(),
        })
    }

    /// What the node keeps of `record`, with the newest finished version it
    /// holds as an entry.
    fn memory(&self, engine: &Engine, node: &NodeId, record: &RecordId) -> Memory {
        let kept = self.memories.get(record);
        let noted = kept.and_then(|kept| kept.finished.as_ref());
        let carried = engine
            .newest_decided(record)
            .filter(|(_, decision)| noted.is_none_or(|noted| noted.version() < decision.record));
        Memory {
            promised: self.promised(engine, node, record),
            latest: kept.and_then(|kept| kept.latest.clone()),
            finished: match carried {
                Some((change, decision)) => Some(Finished {
                    motion: Motion::of(change),
                    decision: decision.clone(),
                }),
                None => noted.cloned(),
            },
        }
    }

    /// The round the node promised or signed in last, without a copy of
    /// anything else it keeps of `record`.
    fn promised(&self, engine: &Engine, node: &NodeId, record: &RecordId) -> Option<OwnRound> {
        let kept = self.memories.get(record);
        // NOTE(ts): a sole voter writes the entry and no note. Its signature
        // there is what says which round it signed in.
        let noted = kept.and_then(|kept| kept.finished.as_ref());
        noted
            .map(|finished| &finished.decision)
            .into_iter()
            .chain(engine.newest_decided(record).map(|(_, decision)| decision))
            .filter(|decision| decision.votes().iter().any(|vote| vote.voter == *node))
            .map(|decision| OwnRound {
                list: decision.list,
                round: decision.round,
            })
            .chain(kept.and_then(|kept| kept.promised))
            .max()
    }

    /// The newest finished version of `record` that the node knows of.
    fn newest(&self, engine: &Engine, record: &RecordId) -> RecordVersion {
        let noted = self
            .memories
            .get(record)
            .and_then(|kept| kept.finished.as_ref())
            .map(Finished::version);
        noted
            .max(engine.newest_decided(record).map(|(_, one)| one.record))
            .unwrap_or(RecordVersion(0))
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Asks the owner's voters to decide `motion` as `version` of its
    /// record. This node is one of them. The version is the one after what
    /// the caller last saw decided, so a change made against an older view
    /// is not decided.
    ///
    /// When an earlier proposer left the version half decided, its motion is
    /// decided and not this one.
    ///
    /// For a level it first asks the voters what they read, beside the round.
    /// It proposes the level once a majority, itself included, said that it
    /// reads it.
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
        self.attempt(motion.record(root), Some((version, motion)))
    }

    /// Finishes the version of `record` that a proposer left half decided,
    /// if there is one. It proposes nothing new.
    ///
    /// # Errors
    ///
    /// As [`Node::decide`].
    pub fn finish(&mut self, record: RecordId) -> Result<Step, WriteError> {
        self.attempt(record, None)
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
            if let Some(at) = self.levels.of(root, package)
                && *to < at.level
            {
                return Err(LevelRefused::NotARaise {
                    package: package.clone(),
                    level: at.level,
                });
            }
        }
        Ok(())
    }

    /// Takes a message about a strict record from the node `from`, which the
    /// caller has authenticated.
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
        // NOTE(ts): asked before what the node keeps of the record is read. So
        // whoever is no voter costs it no more than the message.
        let term = message.term().clone();
        let Some(seat) = seat(
            &self.engine,
            &self.identity,
            &self.marks,
            &term.record.root(),
        ) else {
            return Ok(Step::default());
        };
        if term.owner != seat.owner
            || term.list != seat.list
            || seat.voter(&seat.node).is_none()
            || seat.voter(&from).is_none()
        {
            return Ok(Step::default());
        }
        let open = self.deciding.attempts.get(&term.record);
        if let Some(mark) = seat.forgotten_in(&message, open) {
            self.forgot(mark);
            return Ok(Outcome::Forgotten(mark).into());
        }
        let is_mine = open.is_some_and(|attempt| attempt.term == term);
        // A voter that is behind is asked for each number up to the try's.
        let is_below = open.is_some_and(|attempt| {
            attempt.term.list == term.list
                && attempt.term.round.proposer == term.round.proposer
                && attempt.term.round.number > term.round.number
        });
        match message {
            Message::Prepare { .. } => self.asked_to_promise(from, term),
            Message::Propose(proposal) => self.asked_to_vote(&proposal),
            Message::AskReads {
                packages, below, ..
            } => self.asked_what_it_reads(from, term, &packages, below.as_deref()),
            Message::Reads { stated, .. } => self.hears_what_it_reads(from, &term.record, stated),
            Message::Promised { .. } if is_below => {
                Ok(self.lift(from, &term.record, Some(term.round)))
            }
            Message::Declined {
                why: Declined::At(own),
                ..
            } if is_below => Ok(self.lift(from, &term.record, own)),
            _ if !is_mine => Ok(Step::default()),
            Message::Promised { promised, .. } => {
                let is_ready =
                    self.deciding
                        .attempts
                        .get_mut(&term.record)
                        .is_some_and(|attempt| {
                            attempt.promised(&seat, *promised) && attempt.is_ready(&seat)
                        });
                if is_ready {
                    self.propose(&term.record)
                } else {
                    Ok(Step::default())
                }
            }
            Message::Voted { vote, .. } => {
                let finished = self
                    .deciding
                    .attempts
                    .get_mut(&term.record)
                    .and_then(|attempt| attempt.voted(&seat, vote));
                match finished {
                    Some(finished) => self.decided(&term.record, finished),
                    None => Ok(Step::default()),
                }
            }
            Message::Declined { why, .. } => match why {
                Declined::At(own) => Ok(self.lift(from, &term.record, own)),
                Declined::Finished(finished) => {
                    if finished.motion.record(term.record.root()) != term.record
                        || seat.verify(&term, &finished).is_err()
                    {
                        return Ok(Step::default());
                    }
                    self.learn(&term.record, *finished)
                }
            },
        }
    }

    /// Takes note of a signature of its own that the journal does not count.
    ///
    /// TODO(ts): unit 6 acts here. Such a voter signs nothing more for a
    /// decision, and returns only as a new voter, by a change of the list
    /// that is decided without it.
    fn forgot(&mut self, mark: Mark) {
        self.forgotten.get_or_insert(mark);
    }

    /// The first signature of its own that this node was shown since it was
    /// opened, and that its journal does not count.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn forgotten(&self) -> Result<Option<Mark>, JournalError> {
        self.running()?;
        Ok(self.forgotten)
    }

    /// Looks for a signature of its own in a decision that an entry under
    /// `root` carries. How the entry stands does not depend on it.
    pub(super) fn look_for_forgotten(&mut self, root: &Root, id: &EntryId) {
        let shown = self.engine.kept(id).and_then(|kept| {
            let Body::Read(Content::Change(change)) = &kept.body else {
                return None;
            };
            let decision = change.authority.decision()?;
            let seat = seat(&self.engine, &self.identity, &self.marks, root)?;
            let is_signed = decision.votes().iter().map(|vote| (vote.voter, vote.mark));
            let is_ready = change
                .authority
                .ready()
                .iter()
                .map(|stated| (stated.voter, stated.mark));
            // NOTE(ts): asked first, since the rest copies the change.
            if !is_signed
                .chain(is_ready)
                .any(|(voter, mark)| voter == seat.node && !self.marks.counts(&mark))
            {
                return None;
            }
            let finished = Finished {
                motion: Motion::of(change),
                decision: decision.clone(),
            };
            let term = Term {
                owner: seat.owner,
                record: finished.motion.record(*root),
                list: decision.list,
                round: decision.round,
            };
            seat.forgotten_by(&term, &finished)
        });
        if let Some(mark) = shown {
            self.forgot(mark);
        }
    }

    /// Whether an entry carries this version of `record`, or a later one.
    fn is_carried(&self, record: &RecordId, version: RecordVersion) -> bool {
        self.engine
            .newest_decided(record)
            .is_some_and(|(_, decision)| decision.record >= version)
    }

    /// Ends the tries for a version that an entry carries by now. A walk or a
    /// peer may bring the entry, and may bring what permits it later. It
    /// counts as if the version was decided here: [`Node::newest`] answers it,
    /// and this node signs for no other change at that version.
    ///
    /// A try that led a round to that version keeps the round, since the next
    /// version can be proposed in it.
    pub(super) fn end_overtaken(&mut self) -> Result<(), JournalError> {
        let over: Vec<RecordId> = self
            .deciding
            .attempts
            .iter()
            .filter(|(record, attempt)| {
                attempt
                    .aims_at
                    .is_some_and(|version| self.is_carried(record, version))
            })
            .filter(|(record, attempt)| {
                let memory = self
                    .deciding
                    .memory(&self.engine, &self.identity.node, record);
                seat(&self.engine, &self.identity, &self.marks, &record.root())
                    .is_none_or(|seat| !attempt.holds_the_round(&seat, &memory))
            })
            .map(|(record, _)| record.clone())
            .collect();
        for record in over {
            self.leave_round(&record)?;
            self.deciding.attempts.remove(&record);
        }
        Ok(())
    }

    /// Hears that the own round of `voter` is `own`. A voter behind this
    /// node's try is asked for the number after its own, since it promises no
    /// other. One that is not behind is why the try may fail.
    fn lift(&self, voter: NodeId, record: &RecordId, own: Option<Round>) -> Step {
        let Some(attempt) = self.deciding.attempts.get(record) else {
            return Step::default();
        };
        let asked = attempt.term.round;
        match own {
            Some(own) if own > asked => Outcome::Outranked(own).into(),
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
                    ..attempt.term.clone()
                };
                Step::sending(voter, Message::Prepare { term })
            }
        }
    }

    /// Says which major of each package this build reads, for the change that
    /// follows `below`. Nothing is kept of it but that it was signed. It says
    /// what runs now, and binds this node to nothing.
    ///
    /// It says so only once `below` is finished, and while no later version
    /// is. So what it says before a version is decided serves nothing after.
    fn asked_what_it_reads(
        &mut self,
        from: NodeId,
        term: Term,
        packages: &[Arc<str>],
        below: Option<&Finished>,
    ) -> Result<Step, WriteError> {
        let (ty, subject) = Control::levels();
        let root = term.record.root();
        let Some(seat) = seat(&self.engine, &self.identity, &self.marks, &root) else {
            return Ok(Step::default());
        };
        if term.round.proposer != from
            || term.record != RecordId::new(root, &ty, &subject)
            || below.is_some_and(|below| {
                below.motion.record(root) != term.record || seat.verify(&term, below).is_err()
            })
        {
            return Ok(Step::default());
        }
        let version = below.map_or(RecordVersion(0), Finished::version);
        if self.deciding.newest(&self.engine, &term.record) > version {
            let memory = self
                .deciding
                .memory(&self.engine, &self.identity.node, &term.record);
            return Ok(memory.finished.map_or_else(Step::default, |newest| {
                declined(from, term, Declined::Finished(Box::new(newest)))
            }));
        }
        let following = Following {
            owner: term.owner,
            root,
            version,
        };
        let stated = says_it_reads(&self.build, &seat, &following, packages);
        self.store(Vec::new())?;
        Ok(Step::sending(from, Message::Reads { term, stated }))
    }

    /// Takes what `from` says it reads, in whatever round it was asked. The
    /// statement that makes the majority lets this node propose its level.
    fn hears_what_it_reads(
        &mut self,
        from: NodeId,
        record: &RecordId,
        stated: Option<SignedReads>,
    ) -> Result<Step, WriteError> {
        let (Some(seat), Some(attempt)) = (
            seat(&self.engine, &self.identity, &self.marks, &record.root()),
            self.deciding.attempts.get_mut(record),
        ) else {
            return Ok(Step::default());
        };
        let Some(levels) = attempt.unready() else {
            return Ok(Step::default());
        };
        // NOTE(ts): this is a word to the caller, and nothing rests on it. So
        // no signature is checked.
        let stated = match stated {
            Some(stated) if stated.reads.cover(&levels) => stated,
            stated => {
                return Ok(Outcome::NotReady {
                    voter: from,
                    reads: stated.map(|stated| stated.reads),
                }
                .into());
            }
        };
        if !attempt.stated(&seat, stated) {
            return Ok(Step::default());
        }
        let memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, record);
        let is_free = self.deciding.attempts.get(record).is_some_and(|attempt| {
            attempt.is_ready(&seat) || attempt.holds_the_round(&seat, &memory)
        });
        if is_free {
            self.propose(record)
        } else {
            Ok(Step::default())
        }
    }

    fn asked_to_promise(&mut self, from: NodeId, term: Term) -> Result<Step, WriteError> {
        let Some(seat) = seat(
            &self.engine,
            &self.identity,
            &self.marks,
            &term.record.root(),
        ) else {
            return Ok(Step::default());
        };
        // NOTE(ts): the question is not signed, so only its proposer may ask.
        if term.round.proposer != from {
            return Ok(Step::default());
        }
        // NOTE(ts): anybody on the list may ask, again and again. So what the
        // node keeps is copied only into an answer that shows it.
        let id = &self.identity.node;
        let own = self.deciding.promised(&self.engine, id, &term.record);
        if let Err(own) = seat.take_round(own, term.round) {
            return Ok(declined(from, term, Declined::At(own)));
        }
        let memory = self.deciding.memory(&self.engine, id, &term.record);
        match seat.promise(memory, &term) {
            Err(own) => Ok(declined(from, term, Declined::At(own))),
            Ok((own, promised)) => {
                self.keep_round(&term.record, own)?;
                let promised = Box::new(promised);
                Ok(Step::sending(from, Message::Promised { term, promised }))
            }
        }
    }

    fn asked_to_vote(&mut self, proposal: &Proposal) -> Result<Step, WriteError> {
        let term = proposal.term.clone();
        let proposer = term.round.proposer;
        let Some(seat) = seat(
            &self.engine,
            &self.identity,
            &self.marks,
            &term.record.root(),
        ) else {
            return Ok(Step::default());
        };
        let memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, &term.record);
        match seat.vote(&memory, proposal, self.env.clock.now()) {
            Err(Unsigned::Declined(why)) => Ok(declined(proposer, term, why)),
            Err(Unsigned::Refused(why)) => Ok(Outcome::Refused(why).into()),
            Ok((memory, vote)) => {
                self.keep(&term.record, memory)?;
                Ok(Step::sending(proposer, Message::Voted { term, vote }))
            }
        }
    }

    /// Writes the entry that carries `finished`, so that every holder of the
    /// root learns of it. The proposer does so itself. Another designated
    /// node may, for a proposer that could not.
    ///
    /// # Errors
    ///
    /// As [`Node::write`].
    pub fn carry(&mut self, root: Root, finished: &Finished) -> Result<Entry, WriteError> {
        self.running()?;
        let Finished { motion, decision } = finished.clone();
        let acting = self.for_owner(&root)?;
        let group = self.group();
        let authority = if motion.levels().is_some() {
            Authority::Level {
                decision,
                ready: motion.ready,
            }
        } else {
            Authority::Strict(decision)
        };
        let draft = Draft {
            ty: motion.ty,
            subject: motion.subject,
            edit: motion.edit,
            authority,
        };
        self.change(root, acting, draft, group, None)
    }

    /// The newest finished version of `record` that this node knows of. The
    /// next change is decided at the version after it.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. A stopped node holds
    /// nothing, and `None` would read as a record that nobody decided.
    pub fn newest(&self, record: &RecordId) -> Result<Option<Finished>, JournalError> {
        self.running()?;
        Ok(self
            .deciding
            .memory(&self.engine, &self.identity.node, record)
            .finished)
    }

    /// Every version this node voted for or tried to decide that is not
    /// decided as far as it knows, with whom it waits for. An operator reads
    /// it. It stands after a restart, but for the answers that this node's
    /// own tries had.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed, as for
    /// [`Node::newest`].
    pub fn waiting(&self) -> Result<Vec<Waiting>, JournalError> {
        self.running()?;
        let records: BTreeSet<&RecordId> = self
            .deciding
            .memories
            .keys()
            .chain(self.deciding.attempts.keys())
            .collect();
        Ok(records
            .into_iter()
            .filter_map(|record| self.waits(record))
            .collect())
    }

    fn waits(&self, record: &RecordId) -> Option<Waiting> {
        let seat = seat(&self.engine, &self.identity, &self.marks, &record.root())?;
        let memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, record);
        let finished = memory
            .finished
            .as_ref()
            .map_or(RecordVersion(0), Finished::version);
        let voted = memory
            .latest
            .filter(|(latest, ..)| latest.record > finished)
            .map(|(latest, motion, since)| (latest.record, Some(motion), latest.round, since));
        let attempt = self.deciding.attempts.get(record);
        let asked = attempt
            .filter(|attempt| attempt.proposal().is_none() || attempt.unready().is_some())
            .and_then(|attempt| {
                let (version, motion) = match &attempt.wish {
                    Some((version, motion)) => (*version, Some(motion.clone())),
                    None => (finished.next()?, None),
                };
                (version > finished).then_some((version, motion, attempt.term.round, attempt.since))
            });
        let is_voted = voted.is_some();
        let (version, motion, round, since) = voted.or(asked)?;
        let mut answered = attempt
            .filter(|attempt| attempt.term.round == round)
            .map(|attempt| {
                if is_voted {
                    attempt.voted_for()
                } else {
                    attempt.gathered()
                }
            })
            .unwrap_or_default();
        if !answered.contains(&seat.node) {
            answered.push(seat.node);
        }
        let missing = seat
            .nodes
            .members()
            .iter()
            .filter(|member| member.roles.votes() && !answered.contains(&member.node))
            .map(|member| member.node)
            .collect();
        Some(Waiting {
            record: record.clone(),
            version,
            motion,
            round,
            since,
            answered,
            missing,
        })
    }

    fn attempt(
        &mut self,
        record: RecordId,
        wish: Option<(RecordVersion, Motion)>,
    ) -> Result<Step, WriteError> {
        self.running()?;
        self.owner_or_refuse(&record.root())?;
        self.leave_round(&record)?;
        let memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, &record);
        let seat = seat(&self.engine, &self.identity, &self.marks, &record.root())
            .filter(|seat| seat.voter(&seat.node).is_some())
            .ok_or(WriteError::NotAVoter)?;
        if let Some((wanted, _)) = &wish
            && memory
                .finished
                .as_ref()
                .is_some_and(|finished| finished.version() >= *wanted)
        {
            return Ok(Outcome::NotNext(memory.finished.map(Box::new)).into());
        }
        let now = self.env.clock.now();
        let aims_at = wish
            .as_ref()
            .map(|(version, _)| *version)
            .or_else(|| next(memory.finished.as_ref()));
        // What the voters said they read for the try before.
        let said = self
            .deciding
            .attempts
            .get_mut(&record)
            .map(Attempt::take_ready)
            .unwrap_or_default();
        if let Some(attempt) = self.deciding.attempts.get_mut(&record)
            && attempt.holds_the_round(&seat, &memory)
        {
            attempt.aims_at = aims_at;
            attempt.wish_for(&seat, wish, said);
            attempt.since = now;
            return self.propose(&record);
        }
        let number = seat
            .own_round(memory.promised)
            .map_or(0, |own| own.number)
            .checked_add(1)
            .ok_or(WriteError::RoundsUsedUp)?;
        let term = Term {
            owner: seat.owner,
            record,
            list: seat.list,
            round: Round {
                number,
                proposer: seat.node,
            },
        };
        let mut attempt = Attempt::new(term.clone(), None, now);
        attempt.aims_at = aims_at;
        // A level that follows a version this node does not know finished
        // waits for it, and then the voters are asked.
        let is_next = wish
            .as_ref()
            .is_some_and(|(wanted, _)| next(memory.finished.as_ref()) == Some(*wanted));
        attempt.wish_for(&seat, wish, said);
        let asks = if is_next {
            ask_what_they_read(&self.build, &seat, &mut attempt, memory.finished.as_ref())
        } else {
            Vec::new()
        };
        if seat.nodes.voters() == 1 {
            return match seat.decide_alone(&memory, &term, attempt.wish.as_ref())? {
                Choice::Nothing(newest) => Ok(Outcome::NotNext(newest.map(Box::new)).into()),
                Choice::Unready(_) => Ok(Outcome::NotReady {
                    voter: seat.node,
                    reads: None,
                }
                .into()),
                Choice::Propose(_, finished, _) => self.decided(&term.record, finished),
            };
        }
        let mut step = to_others(&seat, &Message::Prepare { term });
        step.send.extend(asks);
        let record = attempt.term.record.clone();
        self.deciding.attempts.insert(record, attempt);
        Ok(step)
    }

    /// Makes the round of an open try this node's own, if it is not yet, so
    /// that the next try is above it.
    fn leave_round(&mut self, record: &RecordId) -> Result<(), JournalError> {
        let own = self
            .deciding
            .promised(&self.engine, &self.identity.node, record);
        let taken = seat(&self.engine, &self.identity, &self.marks, &record.root())
            .zip(self.deciding.attempts.get(record))
            .filter(|(seat, attempt)| attempt.term.list == seat.list)
            .and_then(|(seat, attempt)| seat.take_round(own, attempt.term.round).ok());
        taken.map_or(Ok(()), |own| self.keep_round(record, own))
    }

    /// Proposes what the promises oblige this node to, or what it wants.
    fn propose(&mut self, record: &RecordId) -> Result<Step, WriteError> {
        let memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, record);
        let now = self.env.clock.now();
        let (Some(seat), Some(attempt)) = (
            seat(&self.engine, &self.identity, &self.marks, &record.root()),
            self.deciding.attempts.get_mut(record),
        ) else {
            return Ok(Step::default());
        };
        let mut choice = attempt.choose(&memory);
        if let Ok(Choice::Unready(below)) = &choice {
            let send = ask_what_they_read(&self.build, &seat, attempt, below.as_ref());
            if attempt.unready().is_some() {
                return Ok(Step {
                    send,
                    outcome: None,
                });
            }
            // What this node reads itself made the majority.
            choice = attempt.choose(&memory);
        }
        let choice = match choice {
            Ok(Choice::Propose(version, motion, below)) => (version, motion, below),
            Ok(Choice::Unready(_)) => return Ok(Step::default()),
            Ok(Choice::Nothing(newest)) => {
                if let Some(newest) = newest {
                    return self.learn(record, newest);
                }
                self.leave_round(record)?;
                self.deciding.attempts.remove(record);
                return Ok(Outcome::NotNext(None).into());
            }
            Err(refused) => {
                self.leave_round(record)?;
                self.deciding.attempts.remove(record);
                return Ok(Outcome::Refused(refused).into());
            }
        };
        match attempt.propose(&seat, &memory, choice, now) {
            Err(Unsigned::Declined(Declined::At(own))) => {
                Ok(own.map_or_else(Step::default, |own| Outcome::Outranked(own).into()))
            }
            Err(Unsigned::Declined(Declined::Finished(newest))) => {
                Ok(Outcome::NotNext(Some(newest)).into())
            }
            Err(Unsigned::Refused(refused)) => Ok(Outcome::Refused(refused).into()),
            Ok((memory, proposal)) => {
                let step = to_others(&seat, &Message::Propose(Box::new(proposal)));
                self.keep(record, memory)?;
                Ok(step)
            }
        }
    }

    /// Takes a version that this node's proposal decided, and goes on to the
    /// motion it was asked for when that is another one.
    fn decided(&mut self, record: &RecordId, finished: Finished) -> Result<Step, WriteError> {
        let entry = if self.is_carried(record, finished.version()) {
            // Its votes came after an entry with the version did, or a later
            // one is finished. There is nothing to write.
            None
        } else {
            self.carry_or_remember(record, &finished)?
        };
        let after = finished.version().next();
        let goes_on = self.deciding.attempts.get(record).is_some_and(|attempt| {
            attempt
                .wish
                .as_ref()
                .is_some_and(|(version, _)| Some(*version) == after)
        });
        let mut step = if goes_on {
            self.propose(record)?
        } else {
            Step::default()
        };
        step.outcome = Some(Outcome::Decided {
            finished: Box::new(finished),
            entry,
        });
        Ok(step)
    }

    /// Writes the entry for a version that this node's proposal decided. The
    /// voters decided, whether or not this node can say so in its own chain.
    /// When it cannot, it keeps the finished version instead.
    fn carry_or_remember(
        &mut self,
        record: &RecordId,
        finished: &Finished,
    ) -> Result<Option<Box<Entry>>, WriteError> {
        match self.carry(record.root(), finished) {
            Ok(entry) => Ok(Some(Box::new(entry))),
            Err(WriteError::NotAccepted(Verdict::Held)) => {
                self.remember(record, finished.clone())?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Keeps a finished version another node decided, and ends the try that
    /// it overtook. The round of that try becomes this node's own, so that the
    /// next one is above it.
    fn learn(&mut self, record: &RecordId, finished: Finished) -> Result<Step, WriteError> {
        let known = self
            .deciding
            .memory(&self.engine, &self.identity.node, record);
        let is_news = known
            .finished
            .as_ref()
            .is_none_or(|known| known.version() < finished.version());
        let was = known.promised;
        let mut memory = Memory {
            finished: newer(known.finished, Some(finished)),
            ..known
        };
        let seat = seat(&self.engine, &self.identity, &self.marks, &record.root());
        let is_over = if let (Some(seat), Some(attempt)) =
            (seat, self.deciding.attempts.get(record))
            && !attempt.holds_the_round(&seat, &memory)
        {
            if let Ok(own) = seat.take_round(memory.promised, attempt.term.round) {
                memory.promised = Some(own);
            }
            true
        } else {
            false
        };
        let newest = memory.finished.clone().map(Box::new);
        if is_news {
            self.keep(record, memory)?;
        } else if let Some(own) = memory.promised.filter(|own| Some(*own) != was) {
            self.keep_round(record, own)?;
        }
        if is_over {
            self.deciding.attempts.remove(record);
        }
        Ok(Outcome::NotNext(newest).into())
    }

    fn remember(&mut self, record: &RecordId, finished: Finished) -> Result<(), JournalError> {
        let mut memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, record);
        if memory
            .finished
            .as_ref()
            .is_none_or(|known| known.version() < finished.version())
        {
            memory.finished = Some(finished);
            self.keep(record, memory)?;
        }
        Ok(())
    }

    /// Stores what this node must keep of `record`. Nothing that rests on it
    /// is handed out before this returns.
    fn keep(&mut self, record: &RecordId, memory: Memory) -> Result<(), JournalError> {
        // NOTE(ts): a proposal that comes again is signed again, and that
        // moves nothing but the count.
        if self.deciding.memories.get(record) == Some(&memory) {
            return self.store(Vec::new());
        }
        let note = Note {
            name: record.to_bytes(),
            value: memory.encode(),
        };
        self.store(vec![note.into()])?;
        self.deciding.memories.insert(record.clone(), memory);
        Ok(())
    }

    /// Commits `notes` with the count of what this node signed, when either
    /// is not in the journal yet. Every note that comes with no entry of its
    /// own is written here. The entries it speaks of were committed before.
    pub(super) fn store(&mut self, mut notes: Vec<NoteEdit>) -> Result<(), JournalError> {
        notes.extend(self.marks.unstored().map(NoteEdit::Keep));
        if notes.is_empty() {
            return Ok(());
        }
        let stored = self.journal.commit_noted(Vec::new(), notes);
        self.or_stop(stored)?;
        self.marks.are_stored();
        Ok(())
    }

    /// Stores this node's own round of `record`, and none of the rest that it
    /// keeps, since that is as it was.
    fn keep_round(&mut self, record: &RecordId, own: OwnRound) -> Result<(), JournalError> {
        let note = Note {
            name: record.round_to_bytes(),
            value: own.encode(),
        };
        self.store(vec![note.into()])?;
        let memory = self.deciding.memories.entry(record.clone()).or_default();
        memory.promised = memory.promised.max(Some(own));
        Ok(())
    }
}

/// This node's place under the owner of `root`, voter or not. `None` while
/// the node does not hold the founding.
fn seat<'a, S: Signer>(
    engine: &'a Engine,
    identity: &'a super::Identity<S>,
    marks: &'a Marks,
    root: &Root,
) -> Option<Seat<'a, S>> {
    let owner = engine.owner(root).ok()?;
    Some(Seat {
        owner: owner.id,
        nodes: owner.nodes,
        list: ListVersion::FIRST,
        node: identity.node,
        key: &identity.key,
        marks,
    })
}

fn to_others<S>(seat: &Seat<'_, S>, message: &Message) -> Step {
    Step {
        send: seat
            .nodes
            .members()
            .iter()
            .filter(|member| member.roles.votes() && member.node != seat.node)
            .map(|member| (member.node, message.clone()))
            .collect(),
        outcome: None,
    }
}

fn says_it_reads<S: Signer>(
    build: &Build,
    seat: &Seat<'_, S>,
    following: &Following,
    packages: &[Arc<str>],
) -> Option<SignedReads> {
    let reads = build.states(packages)?;
    Some(SignedReads::sign(
        following,
        seat.node,
        reads,
        seat.marks.next(),
        seat.key,
    ))
}

/// Says what this node reads of the level that `attempt` wishes for, which
/// follows `below`, and asks every other voter. It asks nothing for any other
/// wish, nothing twice, and nobody once it has a majority.
fn ask_what_they_read<S: Signer>(
    build: &Build,
    seat: &Seat<'_, S>,
    attempt: &mut Attempt,
    below: Option<&Finished>,
) -> Vec<(NodeId, Message)> {
    let Some(levels) = attempt.unready().filter(|_| !attempt.asked) else {
        return Vec::new();
    };
    attempt.asked = true;
    let term = attempt.term.clone();
    let packages: Vec<_> = levels.get().keys().cloned().collect();
    let following = Following {
        owner: seat.owner,
        root: term.record.root(),
        version: below.map_or(RecordVersion(0), Finished::version),
    };
    if let Some(own) = says_it_reads(build, seat, &following, &packages)
        && attempt.stated(seat, own)
    {
        return Vec::new();
    }
    let below = below.cloned().map(Box::new);
    to_others(
        seat,
        &Message::AskReads {
            term,
            packages,
            below,
        },
    )
    .send
}

fn declined(to: NodeId, term: Term, why: Declined) -> Step {
    Step::sending(to, Message::Declined { term, why })
}

impl Step {
    fn sending(to: NodeId, message: Message) -> Self {
        Self {
            send: vec![(to, message)],
            outcome: None,
        }
    }
}

impl From<Outcome> for Step {
    fn from(outcome: Outcome) -> Self {
        Self {
            send: Vec::new(),
            outcome: Some(outcome),
        }
    }
}
