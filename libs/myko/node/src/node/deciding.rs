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
    Authority, Control, Declined, Entry, Finished, ListVersion, Majors, Memory, Message, Motion,
    NodeId, PrincipalId, Proposal, RecordId, RecordVersion, Root, Round, SignedReads, Signer, Term,
    WallTime,
};
use myko_journal::{Journal, JournalError, Note};

use super::{Draft, Node, WriteError};
use crate::{
    level::LevelRefused,
    standing::engine::Engine,
    strict::{Attempt, Choice, ProposalRefused, Seat, Unsigned, newer},
    verdict::{Refusal, Verdict},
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
    /// [`Node::carry`]. There is none either when a later version is finished
    /// already and another entry carries this one.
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
        for Note { name, value } in notes {
            memories.insert(
                RecordId::from_bytes(&name).map_err(unreadable)?,
                Memory::decode(&value).map_err(unreadable)?,
            );
        }
        Ok(Self {
            memories,
            attempts: BTreeMap::new(),
        })
    }

    /// What the node keeps of `record`, with the newest finished version it
    /// holds as an entry.
    fn memory(&self, engine: &Engine, node: &NodeId, record: &RecordId) -> Memory {
        let mut memory = self.memories.get(record).cloned().unwrap_or_default();
        memory.finished = newer(memory.finished, engine.newest_decided(record));
        // NOTE(ts): a sole voter writes the entry and no note. Its signature
        // there is what says which round it signed in.
        if let Some(Finished { decision, .. }) = &memory.finished
            && decision.votes().iter().any(|vote| vote.voter == *node)
        {
            memory.promised = memory.promised.max(Some((decision.list, decision.round)));
        }
        memory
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
        let Some(seat) = seat(&self.engine, &self.identity, &term.record.root()) else {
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
            Message::AskReads { packages, .. } => {
                Ok(self.asked_what_it_reads(from, term, &packages))
            }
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

    /// Says which major of each package this build reads. Nothing is kept of
    /// it. It says what runs now, and binds this node to nothing.
    fn asked_what_it_reads(&self, from: NodeId, term: Term, packages: &[Arc<str>]) -> Step {
        let (ty, subject) = Control::levels();
        let root = term.record.root();
        if term.round.proposer != from || term.record != RecordId::new(root, &ty, &subject) {
            return Step::default();
        }
        let stated = self.says_it_reads(term.owner, packages);
        Step::sending(from, Message::Reads { term, stated })
    }

    fn says_it_reads(&self, owner: PrincipalId, packages: &[Arc<str>]) -> Option<SignedReads> {
        let reads = self.build.states(packages)?;
        let super::Identity { node, key, .. } = &self.identity;
        Some(SignedReads::sign(owner, *node, reads, key))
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
            seat(&self.engine, &self.identity, &record.root()),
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
        let Some(seat) = seat(&self.engine, &self.identity, &term.record.root()) else {
            return Ok(Step::default());
        };
        // NOTE(ts): the question is not signed, so only its proposer may ask.
        if term.round.proposer != from {
            return Ok(Step::default());
        }
        let memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, &term.record);
        match seat.promise(&memory, &term) {
            Err(own) => Ok(declined(from, term, Declined::At(own))),
            Ok((memory, promised)) => {
                self.keep(&term.record, memory)?;
                let promised = Box::new(promised);
                Ok(Step::sending(from, Message::Promised { term, promised }))
            }
        }
    }

    fn asked_to_vote(&mut self, proposal: &Proposal) -> Result<Step, WriteError> {
        let term = proposal.term.clone();
        let proposer = term.round.proposer;
        let Some(seat) = seat(&self.engine, &self.identity, &term.record.root()) else {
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
        self.change(root, acting, draft, group)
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
        let seat = seat(&self.engine, &self.identity, &record.root())?;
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
        let seat = seat(&self.engine, &self.identity, &record.root())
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
        // What the voters said they read for the try before, and what this
        // node reads itself.
        let mut said = self
            .deciding
            .attempts
            .get_mut(&record)
            .map(Attempt::take_ready)
            .unwrap_or_default();
        if let Some(levels) = wish.as_ref().and_then(|(_, motion)| motion.levels()) {
            let packages: Vec<_> = levels.get().keys().cloned().collect();
            said.extend(self.says_it_reads(seat.owner, &packages));
        }
        if let Some(attempt) = self.deciding.attempts.get_mut(&record)
            && attempt.holds_the_round(&seat, &memory)
        {
            attempt.wish_for(&seat, wish, said);
            attempt.since = now;
            return self.propose(&record);
        }
        let number = seat
            .own_round(&memory)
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
        attempt.wish_for(&seat, wish, said);
        if seat.nodes.voters() == 1 {
            return match seat.decide_alone(&memory, &term, attempt.wish.as_ref())? {
                Choice::Nothing(newest) => Ok(Outcome::NotNext(newest.map(Box::new)).into()),
                Choice::Unready => Ok(Outcome::NotReady {
                    voter: seat.node,
                    reads: None,
                }
                .into()),
                Choice::Propose(_, finished, _) => self.decided(&term.record, finished),
            };
        }
        let mut step = to_others(&seat, &Message::Prepare { term });
        step.send.extend(ask_what_they_read(&seat, &mut attempt));
        let record = attempt.term.record.clone();
        self.deciding.attempts.insert(record, attempt);
        Ok(step)
    }

    /// Makes the round of an open try this node's own, if it is not yet, so
    /// that the next try is above it.
    fn leave_round(&mut self, record: &RecordId) -> Result<(), JournalError> {
        let memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, record);
        let taken = seat(&self.engine, &self.identity, &record.root())
            .zip(self.deciding.attempts.get(record))
            .filter(|(seat, attempt)| attempt.term.list == seat.list)
            .and_then(|(seat, attempt)| seat.take_round(&memory, attempt.term.round).ok());
        taken.map_or(Ok(()), |memory| self.keep(record, memory))
    }

    /// Proposes what the promises oblige this node to, or what it wants.
    fn propose(&mut self, record: &RecordId) -> Result<Step, WriteError> {
        let memory = self
            .deciding
            .memory(&self.engine, &self.identity.node, record);
        let now = self.env.clock.now();
        let (Some(seat), Some(attempt)) = (
            seat(&self.engine, &self.identity, &record.root()),
            self.deciding.attempts.get_mut(record),
        ) else {
            return Ok(Step::default());
        };
        let choice = match attempt.choose(&memory) {
            Ok(Choice::Propose(version, motion, below)) => (version, motion, below),
            Ok(Choice::Unready) => {
                return Ok(Step {
                    send: ask_what_they_read(&seat, attempt),
                    outcome: None,
                });
            }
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
        let entry = match self.carry(record.root(), &finished) {
            Ok(entry) => Some(Box::new(entry)),
            // NOTE(ts): the voters decided, whether or not this node can say
            // so in its own chain. It keeps the finished record instead.
            Err(WriteError::NotAccepted(Verdict::Held)) => {
                self.remember(record, finished.clone())?;
                None
            }
            // NOTE(ts): a vote came late. Another node wrote this version and
            // a later one is finished, so there is nothing to write.
            Err(WriteError::NotAccepted(Verdict::Refused(Refusal::StaleRecordVersion))) => None,
            Err(error) => return Err(error),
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

    /// Keeps a finished version another node decided, and ends the try that
    /// it overtook. The round of that try becomes this node's own, so that the
    /// next one is above it.
    fn learn(&mut self, record: &RecordId, finished: Finished) -> Result<Step, WriteError> {
        let known = self
            .deciding
            .memory(&self.engine, &self.identity.node, record);
        let mut memory = Memory {
            finished: newer(known.finished.clone(), Some(finished)),
            ..known.clone()
        };
        let seat = seat(&self.engine, &self.identity, &record.root());
        let is_over = if let (Some(seat), Some(attempt)) =
            (seat, self.deciding.attempts.get(record))
            && !attempt.holds_the_round(&seat, &memory)
        {
            memory = seat
                .take_round(&memory, attempt.term.round)
                .unwrap_or(memory);
            true
        } else {
            false
        };
        let newest = memory.finished.clone().map(Box::new);
        if memory != known {
            self.keep(record, memory)?;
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
        if self.deciding.memories.get(record) == Some(&memory) {
            return Ok(());
        }
        let note = Note {
            name: record.to_bytes(),
            value: memory.encode(),
        };
        let stored = self.journal.commit_noted(Vec::new(), vec![note]);
        self.or_stop(stored)?;
        self.deciding.memories.insert(record.clone(), memory);
        Ok(())
    }
}

/// This node's place under the owner of `root`, voter or not. `None` while
/// the node does not hold the founding.
fn seat<'a, S: Signer>(
    engine: &'a Engine,
    identity: &'a super::Identity<S>,
    root: &Root,
) -> Option<Seat<'a, S>> {
    let owner = engine.owner(root).ok()?;
    Some(Seat {
        owner: owner.id,
        nodes: owner.nodes,
        list: ListVersion::FIRST,
        node: identity.node,
        key: &identity.key,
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

/// Asks every other voter what it reads of the level that `attempt` wishes
/// for. It asks nothing for any other wish, and nothing twice.
fn ask_what_they_read<S>(seat: &Seat<'_, S>, attempt: &mut Attempt) -> Vec<(NodeId, Message)> {
    let Some(levels) = attempt.unready().filter(|_| !attempt.asked) else {
        return Vec::new();
    };
    attempt.asked = true;
    let term = attempt.term.clone();
    let packages = levels.get().keys().cloned().collect();
    to_others(seat, &Message::AskReads { term, packages }).send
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

/// The decision a strict change carries, with what it decided.
pub fn finished_of(change: &myko_entry::Change) -> Option<Finished> {
    Some(Finished {
        motion: Motion::of(change),
        decision: change.authority.decision()?.clone(),
    })
}
