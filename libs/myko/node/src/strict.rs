//! Deciding one version of a strict record, by numbered rounds.
//!
//! This is the whole protocol: what a voter signs, and what a proposer
//! proposes. It is single-value Paxos for each version of each record, with
//! signed promises and votes, under one version of the node list. Everything
//! here is a function of what a voter keeps and of one message. Nothing here
//! stores, sends, or reads a clock.
//!
//! A voter's functions answer with what it must keep. The caller stores that
//! before the answer leaves.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Decision, Declined, Finished, Following, LatestVote, ListVersion, MajorityRefused, Majors,
    Malformed, Mark, Member, Memory, Message, Motion, NodeId, NodeList, OwnRound, PrincipalId,
    Promise, Promised, Proposal, PublicKey, RecordId, RecordVersion, Round, SignedReads, Signer,
    Term, Vote, WallTime, is_majority,
};

use crate::marks::Marks;

/// Why a voter does not sign a proposal that an honest proposer never sends.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProposalRefused {
    #[error("the proposal does not carry the vote of its round's proposer")]
    NotTheProposers,
    #[error("the proposal changes another record than its term names")]
    OtherRecord,
    #[error("no node reads the change: {0}")]
    Unsound(Malformed),
    #[error("the proposal does not carry the version just below its own")]
    NotTheNextVersion,
    #[error("the version below is not finished: {0}")]
    BelowUnfinished(MajorityRefused),
    #[error("no majority promised the round: {0}")]
    NoPromises(MajorityRefused),
    #[error("a promise shows a vote that obliges the proposer to another change")]
    NotTheHighestVote,
    #[error("the proposer proposes a second change in one round")]
    SecondInRound,
    #[error("the change lowers a level that the version below decided")]
    LowersALevel,
    #[error("no majority said that it reads the level: {0}")]
    NotReady(MajorityRefused),
}

/// Why a voter signed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsigned {
    Declined(Declined),
    Refused(ProposalRefused),
}

impl From<ProposalRefused> for Unsigned {
    fn from(refused: ProposalRefused) -> Self {
        Self::Refused(refused)
    }
}

/// The version after `finished`.
pub fn next(finished: Option<&Finished>) -> Option<RecordVersion> {
    finished.map_or(RecordVersion(0), Finished::version).next()
}

/// The one with the higher version.
pub fn newer(one: Option<Finished>, other: Option<Finished>) -> Option<Finished> {
    match (one, other) {
        (Some(one), Some(other)) if other.version() > one.version() => Some(other),
        (None, other) => other,
        (one, _) => one,
    }
}

/// Whether `motion` may follow `below`, judged by the two alone.
fn may_follow(motion: &Motion, below: Option<&Finished>) -> Result<(), ProposalRefused> {
    motion.check().map_err(ProposalRefused::Unsound)?;
    let (Some(levels), Some(before)) = (
        motion.levels(),
        below.and_then(|below| below.motion.levels()),
    ) else {
        return Ok(());
    };
    let lowers = levels
        .get()
        .iter()
        .any(|(package, to)| before.get().get(package).is_some_and(|was| to < was));
    if lowers {
        Err(ProposalRefused::LowersALevel)
    } else {
        Ok(())
    }
}

/// Whether the promises let the proposer propose `change` at `version`: no
/// vote they show is at that version or above, or the highest is for it.
fn is_borne_out(promises: &[Promise], version: RecordVersion, change: &LatestVote) -> bool {
    promises
        .iter()
        .filter_map(|promise| promise.latest)
        .max()
        .is_none_or(|top| {
            top.record < version || top.record == version && top.change == change.change
        })
}

/// One voter of the owner's current list.
#[derive(Clone, Copy)]
pub struct Seat<'a, S> {
    pub owner: PrincipalId,
    pub nodes: &'a NodeList,
    pub list: ListVersion,
    pub node: NodeId,
    pub key: &'a S,
    pub marks: &'a Marks,
}

impl<S: Signer> Seat<'_, S> {
    pub fn voter(&self, node: &NodeId) -> Option<&Member> {
        self.nodes.voter(node)
    }

    fn key_of(&self, node: &NodeId) -> Option<PublicKey> {
        self.voter(node).map(|member| member.key)
    }

    /// Whether `finished` is a version of the record of `term`, decided by
    /// this list.
    pub fn verify(&self, term: &Term, finished: &Finished) -> Result<(), MajorityRefused> {
        finished.verify(self.owner, term.record.root(), self.nodes, self.list)
    }

    /// A mark that this voter signed `message` with, or a part of it, and
    /// that its journal does not count. `None` when it forgot nothing that
    /// the message shows.
    ///
    /// Anybody can write a mark, so only one with a signature that holds
    /// tells anything. None is checked for a mark that the journal counts.
    pub fn forgotten_in(&self, message: &Message, attempt: Option<&Attempt>) -> Option<Mark> {
        let term = message.term();
        let finished = |one: &Finished| self.forgotten_by(term, one);
        let promised = |promise: &Promise| {
            self.forgets(promise.voter, promise.mark, |key| {
                term.is_promised(promise, key)
            })
        };
        let voted = |motion: &Motion, record, vote: &Vote| {
            self.forgets(vote.voter, vote.mark, |key| {
                motion
                    .ballot(self.owner, term.record.root(), record, self.list)
                    .is_voted(&term.round, vote, key)
            })
        };
        match message {
            Message::Prepare { .. }
            | Message::Declined {
                why: Declined::At(_),
                ..
            } => None,
            Message::Promised { promised: all, .. } => promised(&all.promise)
                .or_else(|| {
                    let (latest, motion) = all.promise.latest.zip(all.motion.as_ref())?;
                    self.forgotten_ready(term, motion, latest.record)
                })
                .or_else(|| all.finished.as_ref().and_then(finished)),
            Message::Propose(all) => voted(&all.motion, all.record, &all.vote)
                .or_else(|| all.promises.iter().find_map(promised))
                .or_else(|| self.forgotten_ready(term, &all.motion, all.record))
                .or_else(|| all.below.as_ref().and_then(finished)),
            Message::Voted { vote, .. } => {
                let mine = attempt?.proposal().filter(|mine| mine.term == *term)?;
                voted(&mine.motion, mine.record, vote)
            }
            Message::Declined {
                why: Declined::Finished(one),
                ..
            } => finished(one),
            Message::AskReads { below, .. } => below.as_deref().and_then(finished),
            Message::Reads { stated, .. } => {
                let (version, _) = attempt?.wish.as_ref()?;
                self.forgotten_reads(term, stated.as_ref()?, *version)
            }
        }
    }

    /// As [`Seat::forgotten_in`], of a finished version of the record of
    /// `term`.
    pub fn forgotten_by(&self, term: &Term, finished: &Finished) -> Option<Mark> {
        let Finished { motion, decision } = finished;
        decision
            .votes()
            .iter()
            .find_map(|vote| {
                self.forgets(vote.voter, vote.mark, |key| {
                    motion
                        .ballot(
                            self.owner,
                            term.record.root(),
                            decision.record,
                            decision.list,
                        )
                        .is_voted(&decision.round, vote, key)
                })
            })
            .or_else(|| self.forgotten_ready(term, motion, decision.record))
    }

    fn forgotten_ready(&self, term: &Term, motion: &Motion, record: RecordVersion) -> Option<Mark> {
        motion
            .ready
            .iter()
            .find_map(|stated| self.forgotten_reads(term, stated, record))
    }

    fn forgotten_reads(
        &self,
        term: &Term,
        stated: &SignedReads,
        record: RecordVersion,
    ) -> Option<Mark> {
        self.forgets(stated.voter, stated.mark, |_| {
            stated.is_signed(&self.following(&term.record, record), self.nodes)
        })
    }

    fn forgets(
        &self,
        signer: NodeId,
        mark: Mark,
        is_signed: impl FnOnce(&PublicKey) -> bool,
    ) -> Option<Mark> {
        (signer == self.node && !self.marks.counts(&mark) && is_signed(&self.key.public()))
            .then_some(mark)
    }

    /// This voter's own round, of the one it `promised` last: the highest it
    /// promised or signed in under the list it votes under now.
    pub fn own_round(&self, promised: Option<OwnRound>) -> Option<Round> {
        promised
            .filter(|own| own.list == self.list)
            .map(|own| own.round)
    }

    /// The change that a statement of readiness is for, when that change is
    /// version `record` of the level of the root of `of`.
    const fn following(&self, of: &RecordId, record: RecordVersion) -> Following {
        Following::below(self.owner, of.root(), record)
    }

    /// Makes `round` this voter's own, or answers with the one it has.
    ///
    /// The number may be at most one above its own. So nobody can lift a
    /// voter to a number that no other round can follow, and each number costs
    /// whoever asks for it one request. A signature is under no such bound,
    /// since the promises of a majority come with the proposal.
    pub fn take_round(
        &self,
        promised: Option<OwnRound>,
        round: Round,
    ) -> Result<OwnRound, Option<Round>> {
        let own = self.own_round(promised);
        let number = own.map_or(0, |own| own.number);
        if own.is_some_and(|own| round <= own)
            || round.number == 0
            || round.number > number.saturating_add(1)
        {
            return Err(own);
        }
        Ok(OwnRound {
            list: self.list,
            round,
        })
    }

    /// Promises `term`, or names this voter's own round. The answer shows all
    /// that this voter keeps, so it takes it.
    pub fn promise(
        &self,
        memory: Memory,
        term: &Term,
    ) -> Result<(OwnRound, Promised), Option<Round>> {
        let own = self.take_round(memory.promised, term.round)?;
        let (latest, motion) = memory
            .latest
            .map(|(vote, motion, _)| (vote, motion))
            .unzip();
        let promised = Promised {
            promise: term.promise(self.node, latest, self.marks.next(), self.key),
            motion,
            finished: memory.finished,
        };
        Ok((own, promised))
    }

    /// Votes for `proposal`, or says why not.
    pub fn vote(
        &self,
        memory: &Memory,
        proposal: &Proposal,
        now: WallTime,
    ) -> Result<(Memory, Vote), Unsigned> {
        self.check(memory, proposal)?;
        let Proposal { term, record, .. } = proposal;
        let ballot = proposal
            .motion
            .ballot(self.owner, term.record.root(), *record, self.list);
        let vote = ballot.vote(&term.round, self.node, self.marks.next(), self.key);
        Ok((self.remember(memory, proposal, now), vote))
    }

    /// Whether this voter may sign `proposal`, its own as well.
    fn check(&self, memory: &Memory, proposal: &Proposal) -> Result<(), Unsigned> {
        let term = &proposal.term;
        let cast = self.cast(proposal);
        let root = term.record.root();
        let ballot = proposal
            .motion
            .ballot(self.owner, root, proposal.record, self.list);
        let is_the_proposers = proposal.vote.voter == term.round.proposer
            && self
                .key_of(&proposal.vote.voter)
                .is_some_and(|key| ballot.is_voted(&term.round, &proposal.vote, &key));
        if !is_the_proposers {
            return Err(ProposalRefused::NotTheProposers.into());
        }
        if proposal.motion.record(root) != term.record {
            return Err(ProposalRefused::OtherRecord.into());
        }
        let below = proposal.below.as_ref();
        if next(below) != Some(proposal.record) {
            return Err(ProposalRefused::NotTheNextVersion.into());
        }
        if let Some(below) = below {
            if below.motion.record(root) != term.record {
                return Err(ProposalRefused::OtherRecord.into());
            }
            self.verify(term, below)
                .map_err(ProposalRefused::BelowUnfinished)?;
        }
        // NOTE(ts): a voter signs a version only with the one below it
        // finished, so its latest vote is never above the version after the
        // newest it knows finished. This also refuses every version below
        // its latest vote.
        if let Some(newest) = &memory.finished
            && newest.version() >= proposal.record
        {
            return Err(Unsigned::Declined(Declined::Finished(Box::new(
                newest.clone(),
            ))));
        }
        let own = self.own_round(memory.promised);
        if own.is_some_and(|own| own > term.round) {
            return Err(Unsigned::Declined(Declined::At(own)));
        }
        term.verify_promises(self.nodes, &proposal.promises)
            .map_err(ProposalRefused::NoPromises)?;
        if !is_borne_out(&proposal.promises, proposal.record, &cast) {
            return Err(ProposalRefused::NotTheHighestVote.into());
        }
        if memory.latest.as_ref().is_some_and(|(latest, ..)| {
            latest.record == cast.record
                && latest.list == cast.list
                && latest.round == cast.round
                && latest.change != cast.change
        }) {
            return Err(ProposalRefused::SecondInRound.into());
        }
        may_follow(&proposal.motion, below)?;
        // NOTE(ts): it is not asked what this voter's own build reads. A
        // promise may oblige it to a level it cannot read, and a refusal then
        // could leave the version half decided for good.
        proposal
            .motion
            .verify_ready(&self.following(&term.record, proposal.record), self.nodes)
            .map_err(ProposalRefused::NotReady)?;
        Ok(())
    }

    fn cast(&self, proposal: &Proposal) -> LatestVote {
        LatestVote {
            record: proposal.record,
            list: self.list,
            round: proposal.term.round,
            change: proposal.motion.hash(),
        }
    }

    /// What a voter keeps once it signs `proposal`. To sign in a round is to
    /// promise it, so no vote of a lower round ever takes this one's place.
    fn remember(&self, memory: &Memory, proposal: &Proposal, now: WallTime) -> Memory {
        let since = memory
            .latest
            .as_ref()
            .filter(|(latest, ..)| latest.record == proposal.record)
            .map_or(now, |(.., since)| *since);
        Memory {
            promised: Some(OwnRound {
                list: self.list,
                round: proposal.term.round,
            }),
            latest: Some((self.cast(proposal), proposal.motion.clone(), since)),
            finished: newer(memory.finished.clone(), proposal.below.clone()),
        }
    }

    /// Decides alone, as the one voter of its list. Its own vote is the
    /// majority, so it promises nobody and tells nobody. It is bound to the
    /// highest vote it holds as any proposer is, since a longer list that it
    /// is left of may have decided that.
    pub fn decide_alone(
        &self,
        memory: &Memory,
        term: &Term,
        wish: Option<&(RecordVersion, Motion)>,
    ) -> Result<Choice<Finished>, ProposalRefused> {
        Ok(match choose([Shown::of(memory)], wish)? {
            Choice::Nothing(newest) => Choice::Nothing(newest),
            Choice::Unready(below) => Choice::Unready(below),
            Choice::Propose(version, motion, below) => {
                let ballot = motion.ballot(self.owner, term.record.root(), version, self.list);
                let vote = ballot.vote(&term.round, self.node, self.marks.next(), self.key);
                let decision = Decision::new(version, self.list, term.round, vec![vote]);
                Choice::Propose(version, Finished { motion, decision }, below)
            }
        })
    }
}

/// What one voter shows a proposer.
struct Shown<'a> {
    latest: Option<(&'a LatestVote, &'a Motion)>,
    finished: Option<&'a Finished>,
}

impl<'a> Shown<'a> {
    fn of(memory: &'a Memory) -> Self {
        Self {
            latest: memory
                .latest
                .as_ref()
                .map(|(vote, motion, _)| (vote, motion)),
            finished: memory.finished.as_ref(),
        }
    }

    fn by(promised: &'a Promised) -> Self {
        Self {
            latest: promised
                .promise
                .latest
                .as_ref()
                .zip(promised.motion.as_ref()),
            finished: promised.finished.as_ref(),
        }
    }
}

/// What a proposer may propose, given what a majority showed, itself
/// included.
fn choose<'p>(
    shown: impl IntoIterator<Item = Shown<'p>>,
    wish: Option<&(RecordVersion, Motion)>,
) -> Result<Choice, ProposalRefused> {
    let mut newest: Option<&Finished> = None;
    let mut top: Option<(&LatestVote, &Motion)> = None;
    for Shown { latest, finished } in shown {
        if finished.is_some_and(|finished| {
            newest.is_none_or(|newest| finished.version() > newest.version())
        }) {
            newest = finished;
        }
        if latest.is_some_and(|(vote, _)| top.is_none_or(|(top, _)| vote > top)) {
            top = latest;
        }
    }
    let below = newest.cloned();
    let Some(version) = next(newest) else {
        return Ok(Choice::Nothing(below));
    };
    if let Some((_, motion)) = top.filter(|(vote, _)| vote.record == version) {
        return Ok(Choice::Propose(version, motion.clone(), below));
    }
    match wish {
        Some((wanted, motion)) if *wanted == version => {
            may_follow(motion, newest)?;
            if lacks_ready(motion) {
                Ok(Choice::Unready(below))
            } else {
                Ok(Choice::Propose(version, motion.clone(), below))
            }
        }
        _ => Ok(Choice::Nothing(below)),
    }
}

/// What a proposer does with its majority.
pub enum Choice<M = Motion> {
    /// It proposes this at this version, over this one.
    Propose(RecordVersion, M, Option<Finished>),
    /// Nothing is half decided, and it wants nothing at the next version. The
    /// newest finished version is this one.
    Nothing(Option<Finished>),
    /// It is free to propose its wish, which is a level, and no majority said
    /// yet that it reads it. The level follows this finished version.
    Unready(Option<Finished>),
}

/// Whether `motion` is a level without what the voters read.
fn lacks_ready(motion: &Motion) -> bool {
    motion.ready.is_empty() && motion.levels().is_some()
}

/// One proposer's try to decide a version. It lives in memory: a proposer
/// that stops starts again in a higher round.
pub struct Attempt {
    pub term: Term,
    pub wish: Option<(RecordVersion, Motion)>,
    /// The version it tries to get decided. It is over once that is known.
    pub aims_at: Option<RecordVersion>,
    pub since: WallTime,
    heard: BTreeMap<NodeId, Promised>,
    promises: Vec<Promise>,
    proposal: Option<Proposal>,
    votes: BTreeMap<NodeId, Vote>,
    /// Who said that it reads the level its wish sets.
    ready: BTreeMap<NodeId, SignedReads>,
    /// Whether it asked the voters what they read.
    pub asked: bool,
}

impl Attempt {
    pub const fn new(term: Term, wish: Option<(RecordVersion, Motion)>, since: WallTime) -> Self {
        Self {
            term,
            wish,
            aims_at: None,
            since,
            heard: BTreeMap::new(),
            promises: Vec::new(),
            proposal: None,
            votes: BTreeMap::new(),
            ready: BTreeMap::new(),
            asked: false,
        }
    }

    /// Wishes for something else, with what the voters said they read for the
    /// wish before. A statement holds for any level that it covers and that
    /// follows the same finished version.
    pub fn wish_for<S: Signer>(
        &mut self,
        seat: &Seat<'_, S>,
        wish: Option<(RecordVersion, Motion)>,
        said: impl IntoIterator<Item = SignedReads>,
    ) {
        self.wish = wish;
        self.asked = false;
        self.ready.clear();
        // A caller may hand in a level that carries its statements already.
        if let Some((version, motion)) = &mut self.wish
            && motion
                .verify_ready(&seat.following(&self.term.record, *version), seat.nodes)
                .is_err()
        {
            motion.ready.clear();
        }
        for stated in said {
            self.stated(seat, stated);
        }
    }

    /// What the voters said they read, for the next try.
    pub fn take_ready(&mut self) -> Vec<SignedReads> {
        std::mem::take(&mut self.ready).into_values().collect()
    }

    /// The level it still needs a majority's statements for.
    pub fn unready(&self) -> Option<Majors> {
        self.wish
            .as_ref()
            .filter(|(_, motion)| motion.ready.is_empty())
            .and_then(|(_, motion)| motion.levels())
    }

    /// Takes what a voter says it reads. Answers whether this statement makes
    /// the majority, which happens once for a wish.
    pub fn stated<S: Signer>(&mut self, seat: &Seat<'_, S>, stated: SignedReads) -> bool {
        let (Some(levels), Some((version, _))) = (self.unready(), &self.wish) else {
            return false;
        };
        let following = seat.following(&self.term.record, *version);
        if !stated.reads.cover(&levels) || !stated.is_signed(&following, seat.nodes) {
            return false;
        }
        self.ready.insert(stated.voter, stated);
        if !is_majority(self.ready.len(), seat.nodes.voters()) {
            return false;
        }
        if let Some((_, motion)) = &mut self.wish {
            motion.ready = self.ready.values().cloned().collect();
        }
        true
    }

    /// The voters that gave all it asked for, while it cannot propose its
    /// wish yet.
    pub fn gathered(&self) -> Vec<NodeId> {
        let needs_ready = self.unready().is_some();
        let needs_promises = self.proposal.is_none();
        self.heard
            .keys()
            .chain(self.ready.keys())
            .filter(|voter| !needs_ready || self.ready.contains_key(voter))
            .filter(|voter| !needs_promises || self.heard.contains_key(voter))
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub const fn proposal(&self) -> Option<&Proposal> {
        self.proposal.as_ref()
    }

    /// Whether a promise of `voter` for this round is still of use.
    pub fn waits_for(&self, voter: &NodeId) -> bool {
        self.proposal.is_none() && !self.heard.contains_key(voter)
    }

    /// The voters that voted for its proposal.
    pub fn voted_for(&self) -> Vec<NodeId> {
        self.votes.keys().copied().collect()
    }

    /// Takes a promise. Refuses one that is not signed for this term, or that
    /// shows what does not hold together.
    pub fn promised<S: Signer>(&mut self, seat: &Seat<'_, S>, promised: Promised) -> bool {
        let Promise { voter, latest, .. } = &promised.promise;
        let is_signed = || {
            seat.key_of(voter)
                .is_some_and(|key| self.term.is_promised(&promised.promise, &key))
        };
        let root = self.term.record.root();
        let shows_its_vote = match (latest, &promised.motion) {
            (None, None) => true,
            (Some(latest), Some(motion)) => {
                latest.change == motion.hash()
                    && motion.check().is_ok()
                    && motion.record(root) == self.term.record
                    && next(promised.finished.as_ref()).is_some_and(|next| latest.record <= next)
            }
            _ => false,
        };
        // NOTE(ts): a promise is signed over the hash of the motion, which
        // leaves out what the voters read. One shown without it could not be
        // proposed again.
        let shows_who_reads = || {
            promised
                .motion
                .as_ref()
                .zip(latest.as_ref())
                .is_none_or(|(motion, latest)| {
                    let following = seat.following(&self.term.record, latest.record);
                    motion.verify_ready(&following, seat.nodes).is_ok()
                })
        };
        let shows_a_finished = || {
            promised.finished.as_ref().is_none_or(|finished| {
                finished.motion.record(root) == self.term.record
                    && seat.verify(&self.term, finished).is_ok()
            })
        };
        let holds = shows_its_vote && is_signed() && shows_who_reads() && shows_a_finished();
        if holds && self.proposal.is_none() {
            self.heard.insert(*voter, promised);
        }
        holds
    }

    /// Whether the promises it heard are a majority with its own.
    pub fn is_ready<S>(&self, seat: &Seat<'_, S>) -> bool {
        self.proposal.is_none()
            && is_majority(self.heard.len().saturating_add(1), seat.nodes.voters())
    }

    /// What to propose, given what this node keeps itself.
    pub fn choose(&self, memory: &Memory) -> Result<Choice, ProposalRefused> {
        choose(
            self.heard
                .values()
                .map(Shown::by)
                .chain([Shown::of(memory)]),
            self.wish.as_ref(),
        )
    }

    /// Whether its last proposal was decided and it can propose the next
    /// version in the same round, since a promise covers the record and not
    /// one version.
    pub fn holds_the_round<S: Signer>(&self, seat: &Seat<'_, S>, memory: &Memory) -> bool {
        self.term.list == seat.list
            && seat.own_round(memory.promised) == Some(self.term.round)
            && self.proposal.as_ref().is_some_and(|proposal| {
                memory
                    .finished
                    .as_ref()
                    .is_some_and(|finished| finished.version() >= proposal.record)
            })
    }

    /// Proposes `motion` with this node's own vote, which obeys the checks of
    /// any other. Answers what the node must keep before the proposal leaves.
    pub fn propose<S: Signer>(
        &mut self,
        seat: &Seat<'_, S>,
        memory: &Memory,
        (record, motion, below): (RecordVersion, Motion, Option<Finished>),
        now: WallTime,
    ) -> Result<(Memory, Proposal), Unsigned> {
        if self.promises.is_empty() {
            seat.take_round(memory.promised, self.term.round)
                .map_err(|round| Unsigned::Declined(Declined::At(round)))?;
            let latest = memory.latest.as_ref().map(|(vote, ..)| *vote);
            self.promises = self.heard.values().map(|heard| heard.promise).collect();
            self.promises.push(
                self.term
                    .promise(seat.node, latest, seat.marks.next(), seat.key),
            );
        }
        let ballot = motion.ballot(seat.owner, self.term.record.root(), record, seat.list);
        let vote = ballot.vote(&self.term.round, seat.node, seat.marks.next(), seat.key);
        let proposal = Proposal {
            term: self.term.clone(),
            record,
            motion,
            below,
            promises: self.promises.clone(),
            vote,
        };
        seat.check(memory, &proposal)?;
        self.votes = BTreeMap::from([(seat.node, vote)]);
        self.proposal = Some(proposal.clone());
        Ok((seat.remember(memory, &proposal, now), proposal))
    }

    /// Takes a vote. Answers the finished version when it makes the majority.
    /// `None` for a vote that is not for the proposal, or changes nothing.
    pub fn voted<S: Signer>(&mut self, seat: &Seat<'_, S>, vote: Vote) -> Option<Finished> {
        let Proposal { record, motion, .. } = self.proposal.as_ref()?;
        if is_majority(self.votes.len(), seat.nodes.voters()) {
            return None;
        }
        let round = self.term.round;
        let ballot = motion.ballot(seat.owner, self.term.record.root(), *record, seat.list);
        let key = seat.key_of(&vote.voter)?;
        if !ballot.is_voted(&round, &vote, &key) {
            return None;
        }
        self.votes.insert(vote.voter, vote);
        is_majority(self.votes.len(), seat.nodes.voters()).then(|| Finished {
            motion: motion.clone(),
            decision: Decision::new(
                *record,
                seat.list,
                round,
                self.votes.values().copied().collect(),
            ),
        })
    }
}

#[cfg(test)]
mod rules;
