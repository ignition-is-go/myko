//! Designated nodes, and the proof that a majority of them agreed.
//!
//! An owner has one sequence of decisions, in [`crate::decision`]. A vote signs
//! the hash of one of them, with the list the voter votes on and the round it
//! signs in. The hash covers the list and every decision below, so it says the
//! place and who may vote on it. A voter may sign again in a higher round. One that signs two decisions for
//! one place in one round has proved its own fault.

use std::{collections::BTreeSet, fmt};

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    content::WallTime,
    hash::Digest,
    id::{DecisionId, NodeId, PrincipalId},
    key::{PublicKey, Signature, Signer},
    mark::{Mark, Marked},
};

/// The version of one strict record that a decision makes current. The first
/// is 1. It counts the changes of that record and of nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordVersion(pub u64);

impl RecordVersion {
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(version) => Some(Self(version)),
            None => None,
        }
    }
}

/// A numbered attempt to decide, and the voter whose attempt it is. Rounds
/// are ordered by number and then by proposer, so two proposers never share
/// one. The numbers start at 1 under each list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Round {
    pub number: u64,
    pub proposer: NodeId,
}

impl fmt::Display for Round {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "round {} of {}", self.number, self.proposer)
    }
}

impl Round {
    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.u64(self.number).text(&self.proposer.to_string());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            number: reader.u64("the round's number")?,
            proposer: NodeId::parse(reader.text("the round's proposer")?)?,
        })
    }
}

/// What a designated node signs for its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Signs {
    #[default]
    Nothing,
    /// Receipts. They show that entries were seen, and they judge expiry.
    /// They never count toward which branch of a fork stands.
    Receipts,
    /// Votes, and receipts as well. Every voter signs receipts.
    Votes,
}

/// What a designated node does for its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Roles {
    pub signs: Signs,
    pub hosts_proof_page: bool,
}

impl Roles {
    #[must_use]
    pub const fn votes(self) -> bool {
        matches!(self.signs, Signs::Votes)
    }

    #[must_use]
    pub const fn signs_receipts(self) -> bool {
        matches!(self.signs, Signs::Receipts | Signs::Votes)
    }

    fn write(self, writer: &mut Writer) {
        writer
            .tag(match self.signs {
                Signs::Nothing => 0,
                Signs::Receipts => 1,
                Signs::Votes => 2,
            })
            .tag(u8::from(self.hosts_proof_page));
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let signs = match reader.tag("what a member signs")? {
            0 => Signs::Nothing,
            1 => Signs::Receipts,
            2 => Signs::Votes,
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "what a member signs",
                    tag,
                });
            }
        };
        let hosts_proof_page = match reader.tag("whether a member hosts the proof page")? {
            0 => false,
            1 => true,
            tag => {
                return Err(Malformed::UnknownTag {
                    what: "proof page host",
                    tag,
                });
            }
        };
        Ok(Self {
            signs,
            hosts_proof_page,
        })
    }
}

/// What a voter keeps in its journal, and what the list names it with. A disk
/// that is put back gets a new one, so its voter is another voter to every list
/// that there is.
///
/// Of two admissions of one node the greater is the newer. Nothing on the disk
/// could say that, since all of it goes back with the disk, a count of its
/// starts as well. So the time says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Admission {
    /// When the node took it, by its own clock.
    pub since: WallTime,
    /// Random, so no two are the same.
    pub id: [u8; 16],
}

impl Admission {
    /// The name a node stores its admission under.
    pub const NAME: &'static [u8] = b"myko/admission";

    /// The bytes a journal stores, which end in their own hash.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/admission-kept/2");
        self.write(&mut writer);
        crate::rounds::seal(&writer.finish())
    }

    /// # Errors
    ///
    /// Refuses bytes that do not match their hash.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let mut reader = Reader::new(crate::rounds::unseal(bytes)?, "myko/admission-kept/2")?;
        let admission = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(admission)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.u64(self.since.0).bytes(&self.id);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            since: WallTime(reader.u64("when an admission was taken")?),
            id: reader
                .bytes("an admission")?
                .try_into()
                .map_err(|_| Malformed::Invalid("an admission is 16 bytes"))?,
        })
    }

    /// The admission that follows this one at `now`. It is the greater one also
    /// when the clock went back.
    #[must_use]
    pub fn next(&self, now: WallTime, id: [u8; 16]) -> Self {
        Self {
            since: now.max(WallTime(self.since.0.saturating_add(1))),
            id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    pub node: NodeId,
    pub key: PublicKey,
    pub roles: Roles,
    pub admission: Admission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidList {
    #[error("a node list needs at least one voter")]
    NoVoter,
    #[error("a node list names one node twice")]
    RepeatedNode,
    #[error("a node list names one key twice")]
    RepeatedKey,
    #[error("a node list names one recovery key twice")]
    RepeatedRecoveryKey,
}

/// More than half. Two majorities of one list always share a node.
#[must_use]
pub const fn is_majority(signed: usize, of: usize) -> bool {
    signed > of.saturating_div(2)
}

/// The nodes an owner designated, and its recovery keys in order of rank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeList {
    members: Vec<Member>,
    recovery: Vec<PublicKey>,
}

impl NodeList {
    /// A list with no recovery key.
    ///
    /// # Errors
    ///
    /// Refuses a list with no voter, or with one node or one key named twice.
    pub fn new(mut members: Vec<Member>) -> Result<Self, InvalidList> {
        members.sort_by_key(|member| member.node);
        let nodes: BTreeSet<_> = members.iter().map(|member| member.node).collect();
        let keys: BTreeSet<_> = members.iter().map(|member| member.key).collect();
        if nodes.len() != members.len() {
            Err(InvalidList::RepeatedNode)
        } else if keys.len() != members.len() {
            Err(InvalidList::RepeatedKey)
        } else if members.iter().any(|member| member.roles.votes()) {
            Ok(Self {
                members,
                recovery: Vec::new(),
            })
        } else {
            Err(InvalidList::NoVoter)
        }
    }

    /// This list with these recovery keys, the highest first.
    ///
    /// # Errors
    ///
    /// Refuses a key that is named twice, since it would hold two ranks.
    pub fn recovered_by(self, recovery: Vec<PublicKey>) -> Result<Self, InvalidList> {
        // NOTE(ts): the keys are ranked, so they are not sorted.
        let distinct: BTreeSet<_> = recovery.iter().collect();
        if distinct.len() == recovery.len() {
            Ok(Self { recovery, ..self })
        } else {
            Err(InvalidList::RepeatedRecoveryKey)
        }
    }

    #[must_use]
    pub fn members(&self) -> &[Member] {
        &self.members
    }

    /// The recovery keys, the highest first.
    #[must_use]
    pub fn recovery(&self) -> &[PublicKey] {
        &self.recovery
    }

    #[must_use]
    pub fn member(&self, node: &NodeId) -> Option<&Member> {
        // NOTE(ts): in order of node, by `NodeList::new`.
        let at = self
            .members
            .binary_search_by_key(node, |member| member.node);
        at.ok().and_then(|at| self.members.get(at))
    }

    /// The member, when it is a voter.
    #[must_use]
    pub fn voter(&self, node: &NodeId) -> Option<&Member> {
        self.member(node).filter(|member| member.roles.votes())
    }

    /// How many voters the list has.
    #[must_use]
    pub fn voters(&self) -> usize {
        self.members
            .iter()
            .filter(|member| member.roles.votes())
            .count()
    }

    /// Checks that a majority of this list's voters signed `ballot`. The caller
    /// asks whether this is the list that it names.
    ///
    /// # Errors
    ///
    /// Refuses a vote from a node that is not a voter, a node that votes
    /// twice, a signature that does not match, and fewer than a majority.
    pub fn verify_majority(&self, ballot: &Ballot, votes: &[Vote]) -> Result<(), MajorityRefused> {
        let mut text = ballot.text();
        let start = text.len();
        self.tally(
            votes,
            |vote| vote.voter,
            |vote, key| {
                text.truncate(start);
                vote.mark.write_signed(&mut text);
                key.verify(text.written(), &vote.signature).is_ok()
            },
        )
    }

    /// Checks that a majority of the voters is among those who signed, and
    /// that each signature holds.
    ///
    /// Everything that needs no signature is checked before the first one. A
    /// list that is longer than the voters names one twice or names somebody
    /// else, so no more of it is looked at than there are voters.
    pub(crate) fn tally<T>(
        &self,
        signed: &[T],
        voter: impl Fn(&T) -> NodeId,
        mut is_signed: impl FnMut(&T, &PublicKey) -> bool,
    ) -> Result<(), MajorityRefused> {
        let mut seen = BTreeSet::new();
        for one in signed {
            let voter = voter(one);
            if self.voter(&voter).is_none() {
                return Err(MajorityRefused::NotAVoter(voter));
            }
            if !seen.insert(voter) {
                return Err(MajorityRefused::VotedTwice(voter));
            }
        }
        let voters = self.voters();
        if !is_majority(seen.len(), voters) {
            return Err(MajorityRefused::Minority {
                signed: seen.len(),
                voters,
            });
        }
        for one in signed {
            let voter = voter(one);
            if !self
                .voter(&voter)
                .is_some_and(|member| is_signed(one, &member.key))
            {
                return Err(MajorityRefused::BadSignature(voter));
            }
        }
        Ok(())
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.list(&self.members, |writer, member| {
            writer
                .text(&member.node.to_string())
                .text(&member.key.to_string());
            member.roles.write(writer);
            member.admission.write(writer);
        });
        writer.list(&self.recovery, |writer, key| {
            writer.text(&key.to_string());
        });
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let members = reader.list("the node list", |reader| {
            Ok(Member {
                node: NodeId::parse(reader.text("a member's node id")?)?,
                key: PublicKey::parse(reader.text("a member's key")?)?,
                roles: Roles::read(reader)?,
                admission: Admission::read(reader)?,
            })
        })?;
        strictly_ascending(
            &members,
            |member| member.node,
            "a node list is ordered by node id",
        )?;
        let recovery = reader.list("the recovery keys", |reader| {
            PublicKey::parse(reader.text("a recovery key")?)
        })?;
        Self::new(members)
            .and_then(|list| list.recovered_by(recovery))
            .map_err(|_| Malformed::Invalid("the node list is not a valid list"))
    }

    /// What an acceptance covers of this list.
    pub(crate) fn hash(&self) -> Digest {
        let mut writer = Writer::new("myko/node-list/3");
        self.write(&mut writer);
        Digest::of("myko/node-list-hash/1", &writer.finish())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MajorityRefused {
    #[error("{0} is not a voter on this list")]
    NotAVoter(NodeId),
    #[error("{0} voted twice")]
    VotedTwice(NodeId),
    #[error("the vote of {0} does not match its key")]
    BadSignature(NodeId),
    #[error("{signed} of {voters} voters signed, which is not a majority")]
    Minority { signed: usize, voters: usize },
    #[error("{0} does not say that it reads what the change names")]
    DoesNotRead(NodeId),
    #[error("{0} states its receipts for another place")]
    OtherPlace(NodeId),
    #[error("the decision is made under another list")]
    OtherList(DecisionId),
}

/// What a voter signs: one decision of one owner, in one round of one list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ballot {
    pub owner: PrincipalId,
    pub list: DecisionId,
    pub round: Round,
    pub decision: DecisionId,
}

impl Ballot {
    /// What every vote for this ballot starts with.
    fn text(&self) -> Writer {
        let mut writer = Writer::new("myko/vote/4");
        writer
            .text(&self.owner.to_string())
            .text(&self.list.to_string());
        self.round.write(&mut writer);
        writer.text(&self.decision.to_string());
        writer
    }

    /// The text of the vote that has this mark.
    #[must_use]
    pub fn signing_bytes(&self, mark: &Marked) -> Vec<u8> {
        let mut writer = self.text();
        mark.write_signed(&mut writer);
        writer.finish()
    }

    #[must_use]
    pub fn vote(&self, voter: NodeId, mark: Mark, signer: &impl Signer) -> Vote {
        let mark = Marked::from(mark);
        Vote {
            voter,
            mark,
            signature: signer.sign(&self.signing_bytes(&mark)),
        }
    }

    /// Whether `vote` was signed with `key` for this ballot.
    #[must_use]
    pub fn is_voted(&self, vote: &Vote, key: &PublicKey) -> bool {
        key.verify(&self.signing_bytes(&vote.mark), &vote.signature)
            .is_ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vote {
    pub voter: NodeId,
    pub mark: Marked,
    pub signature: Signature,
}

impl Vote {
    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.text(&self.voter.to_string());
        self.mark.write(writer);
        writer.text(&self.signature.to_string());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            voter: NodeId::parse(reader.text("a voter")?)?,
            mark: Marked::read(reader)?,
            signature: Signature::parse(reader.text("a vote")?)?,
        })
    }
}

/// Why a decision is finished: votes of a majority of its list, in one round.
/// The decision names the list.
///
/// TODO(ts): the signature of a recovery key is the other proof there is. It
/// comes with recovery, as a second form of this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    pub round: Round,
    votes: Vec<Vote>,
}

impl Proof {
    #[must_use]
    pub fn new(round: Round, mut votes: Vec<Vote>) -> Self {
        votes.sort_by_key(|vote| vote.voter);
        Self { round, votes }
    }

    /// What each of the votes signs, if they are for `decision` of `owner`, which
    /// is made under `list`.
    #[must_use]
    pub const fn ballot(
        &self,
        owner: PrincipalId,
        list: DecisionId,
        decision: DecisionId,
    ) -> Ballot {
        Ballot {
            owner,
            list,
            round: self.round,
            decision,
        }
    }

    #[must_use]
    pub fn votes(&self) -> &[Vote] {
        &self.votes
    }

    /// This, as anybody but a voter gets it.
    #[must_use]
    pub fn sealed(&self) -> Self {
        Self {
            votes: self
                .votes
                .iter()
                .map(|vote| Vote {
                    mark: vote.mark.sealed(),
                    ..*vote
                })
                .collect(),
            ..*self
        }
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        self.round.write(writer);
        writer.list(&self.votes, |writer, vote| vote.write(writer));
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let round = Round::read(reader)?;
        let votes = reader.list("the votes", Vote::read)?;
        // NOTE(ts): a repeated voter is ordered but not ascending, so it is
        // refused here as a second encoding of one proof.
        strictly_ascending(&votes, |vote| vote.voter, "votes are ordered by voter")?;
        Ok(Self { round, votes })
    }
}
