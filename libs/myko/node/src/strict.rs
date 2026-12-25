//! Deciding the next place of an owner's sequence, by numbered rounds.
//!
//! This is the whole protocol: what a voter signs, and what a proposer
//! proposes. It is single-value Paxos for each place, with signed promises
//! and votes, under the list that the decisions below the place put in force.
//! The rules are in `model/federation/SEQUENCE.md`, and the numbers here are
//! its sentences. Nothing here stores, sends, or reads a clock.
//!
//! A voter's functions answer with what it must keep. The caller stores that
//! before the answer leaves.

use std::collections::BTreeMap;

use myko_entry::{
    Admission, Ballot, ChainHead, Chains, Decided, Decision, DecisionId, Finished, Kept, KeptVote,
    MajorityRefused, Marked, Message, NodeId, OwnRound, Promise, Proof, Proposal, PublicKey,
    RemovalRefused, Round, Signer, Term, Vote, WallTime, is_majority,
};

use crate::{
    line::{DecisionRefused, Line},
    marks::Marks,
};

/// Why a voter does not sign a proposal that an honest proposer never sends.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProposalRefused {
    #[error("the proposal does not carry the vote of its round's proposer")]
    NotTheProposers,
    #[error("the proposal is for another list than the one in force for its place")]
    OtherList,
    #[error("no majority promised the round: {0}")]
    NoPromises(MajorityRefused),
    #[error("a promise shows a finished decision that is not below the proposal")]
    ShowsANewer(DecisionId),
    #[error("a promise shows a vote that obliges the proposer to another decision")]
    NotTheHighestVote,
    #[error("the proposer proposes a second decision in one round")]
    SecondInRound,
    #[error(transparent)]
    Decision(#[from] DecisionRefused),
}

/// Why a voter signed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsigned {
    /// Its own round is above the proposal's.
    Outranked(Round),
    /// It holds the place of the proposal finished.
    IsPast,
    /// It lacks the decision that the proposal is above.
    IsBehind,
    /// The list in force does not name it with the admission that it has now,
    /// or a finished decision or the proposal has a form it does not read.
    MayNot,
    /// It lacks the entries up to this one, which a removal of a key names. So
    /// it cannot judge the removal yet.
    Lacks(ChainHead),
    Refused(ProposalRefused),
}

impl<R: Into<ProposalRefused>> From<R> for Unsigned {
    fn from(refused: R) -> Self {
        Self::Refused(refused.into())
    }
}

/// What a node keeps of one owner's sequence.
///
/// The round, the vote and the statement each name the list or the place that
/// they are for. So each says nothing any more once that is over, and none has
/// to be taken away.
pub struct Voter {
    pub line: Line,
    pub round: Option<OwnRound>,
    pub vote: Option<KeptVote>,
    /// The decision that its last statement of receipts names.
    pub statement: Option<DecisionId>,
}

impl Voter {
    pub const fn new(line: Line) -> Self {
        Self {
            line,
            round: None,
            vote: None,
            statement: None,
        }
    }

    /// The highest round it promised or signed in under the list in force.
    pub fn own_round(&self) -> Option<Round> {
        self.round
            .filter(|own| own.list == self.line.list().0)
            .map(|own| own.round)
    }

    /// Its last vote, when that is for the next place.
    pub fn kept(&self) -> Option<&KeptVote> {
        self.vote.as_ref().filter(|kept| {
            kept.decision.below() == self.line.newest() && kept.list == self.line.list().0
        })
    }

    /// Whether it stated its receipts for the next place. It signs none until
    /// that place is finished.
    pub fn is_stating(&self) -> bool {
        self.statement == Some(self.line.newest())
    }
}

/// One node that may vote for one owner, with all that it judges by.
#[derive(Clone, Copy)]
pub struct Seat<'a, S> {
    pub voter: &'a Voter,
    pub node: NodeId,
    pub key: &'a S,
    pub admission: Admission,
    pub marks: &'a Marks,
    /// The entries that this node holds.
    pub chains: &'a dyn Chains,
}

impl<S: Signer> Seat<'_, S> {
    /// Whether this node votes on the next place.
    pub fn votes(&self) -> bool {
        let (_, nodes) = self.voter.line.list();
        self.voter.line.unread().is_none()
            && nodes.voter(&self.node).is_some()
            && self
                .voter
                .line
                .names(&self.node, &self.key.public(), self.admission)
    }

    /// The one voter of the list in force, when that is this node.
    pub fn is_alone(&self) -> bool {
        self.votes() && self.voter.line.list().1.voters() == 1
    }

    /// Makes `round` this voter's own, or answers with the one it has.
    ///
    /// The number may be at most one above its own (4). So nobody can lift a
    /// voter to a number that no other round can follow. A signature is under
    /// no such bound, since the promises of a majority come with the proposal.
    pub fn take_round(&self, round: Round) -> Result<OwnRound, Option<Round>> {
        let own = self.voter.own_round();
        let number = own.map_or(0, |own| own.number);
        if own.is_some_and(|own| round <= own)
            || round.number == 0
            || round.number > number.saturating_add(1)
        {
            return Err(own);
        }
        Ok(OwnRound {
            list: self.voter.line.list().0,
            round,
        })
    }

    /// Promises `term`, which is under the list in force, or names this
    /// voter's own round (6).
    pub fn promise(&self, term: &Term) -> Result<(OwnRound, Promise), Option<Round>> {
        let own = self.take_round(term.round)?;
        let kept = self.voter.kept().map(|kept| Kept {
            round: kept.round,
            decision: kept.decision.id(),
        });
        let promise = term.promise(
            self.node,
            self.voter.line.newest(),
            kept,
            self.marks.next(),
            self.key,
        );
        Ok((own, promise))
    }

    /// Votes for `proposal`, or says why not (8).
    pub fn vote(
        &self,
        proposal: &Proposal,
        now: WallTime,
    ) -> Result<(OwnRound, KeptVote, Vote), Unsigned> {
        self.check(proposal)?;
        let vote = proposal.term.ballot(proposal.decision.id()).vote(
            self.node,
            self.marks.next(),
            self.key,
        );
        Ok((
            OwnRound {
                list: proposal.term.list,
                round: proposal.term.round,
            },
            self.kept_with(proposal, now),
            vote,
        ))
    }

    /// Whether this voter may sign `proposal`, its own as well.
    pub fn check(&self, proposal: &Proposal) -> Result<(), Unsigned> {
        let Proposal {
            term,
            decision,
            promises,
            vote,
        } = proposal;
        let line = &self.voter.line;
        if decision.owner() != line.owner() || line.place_of(&decision.below()).is_none() {
            return Err(Unsigned::IsBehind);
        }
        if decision.below() != line.newest() {
            return Err(Unsigned::IsPast);
        }
        if !self.votes() || !decision.is_read() {
            return Err(Unsigned::MayNot);
        }
        let (list, nodes) = line.list();
        if term.list != list || term.owner != line.owner() {
            return Err(ProposalRefused::OtherList.into());
        }
        let ballot = term.ballot(decision.id());
        let is_the_proposers = vote.voter == term.round.proposer
            && nodes
                .voter(&vote.voter)
                .is_some_and(|member| ballot.is_voted(vote, &member.key));
        if !is_the_proposers {
            return Err(ProposalRefused::NotTheProposers.into());
        }
        if let Some(own) = self.voter.own_round().filter(|own| *own > term.round) {
            return Err(Unsigned::Outranked(own));
        }
        term.verify_promises(nodes, promises)
            .map_err(ProposalRefused::NoPromises)?;
        if !promises
            .iter()
            .any(|promise| promise.voter == term.round.proposer)
        {
            return Err(ProposalRefused::NotTheProposers.into());
        }
        if let Some(newer) = promises
            .iter()
            .find(|promise| line.place_of(&promise.finished).is_none())
        {
            return Err(ProposalRefused::ShowsANewer(newer.finished).into());
        }
        if highest(promises, decision.below()).is_some_and(|top| top.decision != decision.id()) {
            return Err(ProposalRefused::NotTheHighestVote.into());
        }
        if self
            .voter
            .kept()
            .is_some_and(|kept| kept.round == term.round && kept.decision.id() != decision.id())
        {
            return Err(ProposalRefused::SecondInRound.into());
        }
        line.admits(decision, self.chains)
            .map_err(|refused| match refused {
                DecisionRefused::Removal(RemovalRefused::EntriesMissing(head)) => {
                    Unsigned::Lacks(head)
                }
                refused => refused.into(),
            })
    }

    fn kept_with(&self, proposal: &Proposal, now: WallTime) -> KeptVote {
        KeptVote {
            list: proposal.term.list,
            round: proposal.term.round,
            decision: proposal.decision.clone(),
            since: self.voter.kept().map_or(now, |kept| kept.since),
        }
    }

    /// Decides alone, as the one voter of its list. Its own vote is the
    /// majority, so it promises nobody and tells nobody. The round is the one
    /// that it has, since nobody else may use one. Answers the round when that
    /// is a new one.
    pub fn decide_alone(
        &self,
        decision: Decision,
    ) -> Result<(Finished, Option<OwnRound>), ProposalRefused> {
        self.voter.line.admits(&decision, self.chains)?;
        let (list, _) = self.voter.line.list();
        let own = self.voter.own_round();
        let round = own.unwrap_or(Round {
            number: 1,
            proposer: self.node,
        });
        let term = Term {
            owner: self.voter.line.owner(),
            list,
            round,
        };
        let vote = term
            .ballot(decision.id())
            .vote(self.node, self.marks.next(), self.key);
        let proof = Proof::new(list, round, vec![vote]);
        let taken = own.is_none().then_some(OwnRound { list, round });
        Ok((Finished { decision, proof }, taken))
    }

    /// A mark that this voter signed under its present admission, that
    /// `proposal` shows, and that its journal does not count (20).
    pub fn forgotten_in(&self, proposal: &Proposal) -> Option<Marked> {
        let Proposal {
            term,
            decision,
            promises,
            vote,
        } = proposal;
        let ballot = term.ballot(decision.id());
        self.forgets(term.list, vote.voter, &vote.mark, |key| {
            ballot.is_voted(vote, key)
        })
        .or_else(|| {
            promises.iter().find_map(|promise| {
                self.forgets(term.list, promise.voter, &promise.mark, |key| {
                    term.is_promised(promise, key)
                })
            })
        })
    }

    /// As [`Seat::forgotten_in`], of the votes that finished a decision.
    pub fn forgotten_by(&self, finished: &Finished) -> Option<Marked> {
        let Finished { decision, proof } = finished;
        let term = Term {
            owner: decision.owner(),
            list: proof.list,
            round: proof.round,
        };
        let ballot = term.ballot(decision.id());
        proof.votes().iter().find_map(|vote| {
            self.forgets(proof.list, vote.voter, &vote.mark, |key| {
                ballot.is_voted(vote, key)
            })
        })
    }

    /// As [`Seat::forgotten_in`], of the vote behind an entry. An entry holds
    /// only the hash of a mark, so the round tells: a voter stores the round
    /// before it votes in it. A voter that decides alone stores the decision.
    pub fn forgotten_behind(&self, decided: &Decided) -> Option<Marked> {
        let proof = &decided.backing.proof;
        let vote = proof.votes().iter().find(|vote| vote.voter == self.node)?;
        let line = &self.voter.line;
        let decision = decided.decision();
        let is_alone = line.list_named(&proof.list)?.voters() == 1;
        let own = self.voter.round.filter(|own| own.list == proof.list);
        if line.place_of(&decision).is_some()
            || !is_alone && own.is_some_and(|own| own.round >= proof.round)
        {
            return None;
        }
        let ballot = Ballot {
            owner: decided.owner,
            list: proof.list,
            round: proof.round,
            decision,
        };
        self.is_present(&proof.list)
            .then(|| ballot.is_voted(vote, &self.key.public()))?
            .then_some(vote.mark)
    }

    /// A promise or a vote that another node hands back.
    pub fn forgotten_answer(&self, message: &Message) -> Option<Marked> {
        match message {
            Message::Promised { term, promise, .. } => {
                self.forgets(term.list, promise.voter, &promise.mark, |key| {
                    term.is_promised(promise, key)
                })
            }
            Message::Voted {
                term,
                decision,
                vote,
            } => self.forgets(term.list, vote.voter, &vote.mark, |key| {
                term.ballot(*decision).is_voted(vote, key)
            }),
            _ => None,
        }
    }

    /// Whether `list` names this node under its present admission. A list with
    /// an older one says nothing of this one.
    fn is_present(&self, list: &DecisionId) -> bool {
        self.voter
            .line
            .list_named(list)
            .and_then(|nodes| nodes.member(&self.node))
            .is_some_and(|member| member.admission == self.admission)
    }

    /// Anybody can write a mark, so only one with a signature that holds tells
    /// anything. None is checked for a mark that the journal counts.
    fn forgets(
        &self,
        list: DecisionId,
        signer: NodeId,
        marked: &Marked,
        is_signed: impl FnOnce(&PublicKey) -> bool,
    ) -> Option<Marked> {
        let mark = marked.mark()?;
        (signer == self.node
            && !self.marks.counts(&mark)
            && self.is_present(&list)
            && is_signed(&self.key.public()))
        .then_some(*marked)
    }
}

/// The highest vote that `promises` show for the place right above `below`. A
/// promise shows a vote only for the place above its newest finished decision,
/// so one that shows an older decision has none for this place.
fn highest(promises: &[Promise], below: DecisionId) -> Option<Kept> {
    promises
        .iter()
        .filter(|promise| promise.finished == below)
        .filter_map(|promise| promise.kept)
        .max()
}

/// What a proposer may propose.
pub enum Choice {
    /// It is bound to this one.
    Bound(Decision),
    /// Nothing is half decided at the place, as far as a majority shows.
    Free,
}

/// One proposer's round. It lives in memory: a proposer that stops starts
/// again in a higher one. It serves for each later place until the list
/// changes.
pub struct Attempt {
    pub term: Term,
    pub since: WallTime,
    heard: BTreeMap<NodeId, (Promise, Option<Decision>)>,
    proposal: Option<Proposal>,
    votes: BTreeMap<NodeId, Vote>,
}

impl Attempt {
    /// A try in the round of `own`, which is this node's promise and is stored
    /// already.
    pub fn new(term: Term, own: &Promise, kept: Option<Decision>, since: WallTime) -> Self {
        Self {
            term,
            since,
            heard: BTreeMap::from([(own.voter, (*own, kept))]),
            proposal: None,
            votes: BTreeMap::new(),
        }
    }

    pub const fn proposal(&self) -> Option<&Proposal> {
        self.proposal.as_ref()
    }

    /// The voters that promised, or that voted once there is a proposal.
    pub fn answered(&self) -> Vec<NodeId> {
        if self.proposal.is_some() {
            self.votes.keys().copied().collect()
        } else {
            self.heard.keys().copied().collect()
        }
    }

    /// Whether a promise of `voter` is still of use.
    pub fn waits_for(&self, voter: &NodeId) -> bool {
        self.proposal.is_none() && !self.heard.contains_key(voter)
    }

    /// Whether `voter` was sent the proposal and did not vote.
    pub fn waits_for_vote(&self, voter: &NodeId) -> bool {
        self.proposal.is_some() && !self.votes.contains_key(voter)
    }

    /// Takes a promise. Refuses one that is not signed for this term, or that
    /// shows a vote without its decision.
    pub fn promised(&mut self, line: &Line, promise: &Promise, kept: Option<Decision>) -> bool {
        let shows_its_vote = match (&promise.kept, &kept) {
            (None, None) => true,
            (Some(vote), Some(decision)) => {
                vote.decision == decision.id()
                    && decision.owner() == self.term.owner
                    && decision.below() == promise.finished
            }
            _ => false,
        };
        let is_signed = || {
            let (list, nodes) = line.list();
            list == self.term.list
                && nodes
                    .voter(&promise.voter)
                    .is_some_and(|member| self.term.is_promised(promise, &member.key))
        };
        let holds = shows_its_vote && is_signed();
        if holds {
            self.heard
                .entry(promise.voter)
                .or_insert_with(|| (*promise, kept));
        }
        holds
    }

    /// The promises that show only decisions which `line` holds. One that
    /// shows another says that this node is behind.
    fn useful(&self, line: &Line) -> impl Iterator<Item = &(Promise, Option<Decision>)> {
        self.heard
            .values()
            .filter(|(promise, _)| line.place_of(&promise.finished).is_some())
    }

    /// Ends a proposal whose place is finished, so that the round can serve for
    /// the next one.
    pub fn move_on(&mut self, line: &Line) {
        if self
            .proposal
            .as_ref()
            .is_some_and(|proposal| proposal.decision.below() != line.newest())
        {
            self.proposal = None;
            self.votes.clear();
        }
    }

    /// Whether a majority of the list in force promised this round, this node
    /// is not above it, and nothing is proposed in it for the next place.
    pub fn may_propose(&self, voter: &Voter) -> bool {
        let (list, nodes) = voter.line.list();
        self.proposal.is_none()
            && self.holds(voter, list)
            && is_majority(self.useful(&voter.line).count(), nodes.voters())
    }

    /// Whether this round can still finish anything.
    pub fn is_live(&self, voter: &Voter) -> bool {
        self.holds(voter, voter.line.list().0)
    }

    fn holds(&self, voter: &Voter, list: DecisionId) -> bool {
        self.term.list == list && voter.own_round() == Some(self.term.round)
    }

    /// What the promises let it propose for the next place (7).
    pub fn choose(&self, line: &Line) -> Choice {
        self.useful(line)
            .filter(|(promise, _)| promise.finished == line.newest())
            .filter_map(|(promise, decision)| Some((promise.kept?, decision.as_ref()?)))
            .max_by_key(|(kept, _)| *kept)
            .map_or(Choice::Free, |(_, decision)| {
                Choice::Bound(decision.clone())
            })
    }

    /// Proposes `decision` with this node's own vote, which obeys the checks
    /// of any other. Answers what the node must keep before the proposal
    /// leaves.
    pub fn propose<S: Signer>(
        &mut self,
        seat: &Seat<'_, S>,
        decision: Decision,
        now: WallTime,
    ) -> Result<(KeptVote, Proposal), Unsigned> {
        let promises = self
            .useful(&seat.voter.line)
            .map(|(promise, _)| *promise)
            .collect();
        let vote = self
            .term
            .ballot(decision.id())
            .vote(seat.node, seat.marks.next(), seat.key);
        let proposal = Proposal {
            term: self.term,
            decision,
            promises,
            vote,
        };
        seat.check(&proposal)?;
        self.votes = BTreeMap::from([(seat.node, vote)]);
        self.proposal = Some(proposal.clone());
        Ok((seat.kept_with(&proposal, now), proposal))
    }

    /// Takes a vote. Answers the finished decision when it makes the majority.
    /// `None` for a vote that is not for the proposal, or changes nothing.
    pub fn voted(&mut self, line: &Line, vote: Vote) -> Option<Finished> {
        let proposal = self.proposal.as_ref()?;
        let (list, nodes) = line.list();
        let ballot = proposal.term.ballot(proposal.decision.id());
        if list != self.term.list || !ballot.is_voted(&vote, &nodes.voter(&vote.voter)?.key) {
            return None;
        }
        self.votes.insert(vote.voter, vote);
        is_majority(self.votes.len(), nodes.voters()).then(|| Finished {
            decision: proposal.decision.clone(),
            proof: Proof::new(
                self.term.list,
                self.term.round,
                self.votes.values().copied().collect(),
            ),
        })
    }
}

#[cfg(test)]
mod rules;
