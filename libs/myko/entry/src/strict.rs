//! Designated nodes and the proof that a majority of them agreed.
//!
//! A strict record is one subject with one line of versions. A vote signs a
//! ballot that names the record, its next version, the node list version and
//! a hash of the change, and with it the round it is cast in. A voter may sign
//! again in a higher round. One that signs two changes at one version in one
//! round has proved its own fault.

use std::{collections::BTreeSet, fmt, num::NonZeroU64};

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    hash::Digest,
    id::{NodeId, PrincipalId, Root},
    key::{PublicKey, Signature, Signer},
    mark::Mark,
    subject::{Subject, TypeName},
};

/// The version of an owner's node list. The founding is version 1, and each
/// change raises it by exactly one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ListVersion(NonZeroU64);

impl ListVersion {
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(version) => Some(Self(version)),
            None => None,
        }
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        NonZeroU64::new(reader.u64("the node list version")?)
            .map(Self)
            .ok_or(Malformed::Invalid("node list versions start at 1"))
    }
}

/// The version of one strict record that a decision makes current. The first
/// is 1.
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
/// one.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    pub node: NodeId,
    pub key: PublicKey,
    pub roles: Roles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidList {
    #[error("a node list needs at least one voter")]
    NoVoter,
    #[error("a node list names one node twice")]
    RepeatedNode,
    #[error("a node list names one key twice")]
    RepeatedKey,
}

/// More than half. Two majorities of one list always share a node.
#[must_use]
pub const fn is_majority(signed: usize, of: usize) -> bool {
    signed > of.saturating_div(2)
}

/// The nodes an owner designated, at one version of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeList(Vec<Member>);

impl NodeList {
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
            Ok(Self(members))
        } else {
            Err(InvalidList::NoVoter)
        }
    }

    #[must_use]
    pub fn members(&self) -> &[Member] {
        &self.0
    }

    #[must_use]
    pub fn member(&self, node: &NodeId) -> Option<&Member> {
        // NOTE(ts): in order of node, by `NodeList::new`.
        let at = self.0.binary_search_by_key(node, |member| member.node);
        at.ok().and_then(|at| self.0.get(at))
    }

    /// The member, when it is a voter.
    #[must_use]
    pub fn voter(&self, node: &NodeId) -> Option<&Member> {
        self.member(node).filter(|member| member.roles.votes())
    }

    #[must_use]
    pub fn voters(&self) -> usize {
        self.0.iter().filter(|member| member.roles.votes()).count()
    }

    /// Checks that a majority of this list's voters signed `ballot` in
    /// `round`.
    ///
    /// # Errors
    ///
    /// Refuses a vote from a node that is not a voter, a node that votes
    /// twice, a signature that does not match, and fewer than a majority.
    pub fn verify_majority(
        &self,
        ballot: &Ballot,
        round: &Round,
        votes: &[Vote],
    ) -> Result<(), MajorityRefused> {
        let mut text = ballot.text(round);
        let start = text.len();
        self.tally(
            votes,
            |vote| vote.voter,
            |vote, key| {
                text.truncate(start);
                vote.mark.write(&mut text);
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
        writer.list(&self.0, |writer, member| {
            writer
                .text(&member.node.to_string())
                .text(&member.key.to_string());
            member.roles.write(writer);
        });
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let members = reader.list("the node list", |reader| {
            Ok(Member {
                node: NodeId::parse(reader.text("a member's node id")?)?,
                key: PublicKey::parse(reader.text("a member's key")?)?,
                roles: Roles::read(reader)?,
            })
        })?;
        strictly_ascending(
            &members,
            |member| member.node,
            "a node list is ordered by node id",
        )?;
        Self::new(members).map_err(|_| Malformed::Invalid("the node list is not a valid list"))
    }

    fn hash(&self) -> Digest {
        let mut writer = Writer::new("myko/node-list/1");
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
    #[error("the votes were cast under another version of the node list")]
    OtherList(ListVersion),
}

/// What a voter signs, in one round: one change to one version of one
/// record, under one version of the node list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ballot {
    pub owner: PrincipalId,
    pub root: Root,
    pub ty: TypeName,
    pub subject: Subject,
    pub record: RecordVersion,
    pub list: ListVersion,
    pub change: Digest,
}

impl Ballot {
    /// What every vote for this ballot in `round` starts with.
    fn text(&self, round: &Round) -> Writer {
        let mut writer = Writer::new("myko/vote/3");
        writer
            .text(&self.owner.to_string())
            .text(&self.root.to_string());
        self.ty.write(&mut writer);
        self.subject.write(&mut writer);
        writer.u64(self.record.0).u64(self.list.get());
        round.write(&mut writer);
        writer.text(&self.change.to_string());
        writer
    }

    /// The text of the vote that has this mark.
    #[must_use]
    pub fn signing_bytes(&self, round: &Round, mark: &Mark) -> Vec<u8> {
        let mut writer = self.text(round);
        mark.write(&mut writer);
        writer.finish()
    }

    #[must_use]
    pub fn vote(&self, round: &Round, voter: NodeId, mark: Mark, signer: &impl Signer) -> Vote {
        Vote {
            voter,
            mark,
            signature: signer.sign(&self.signing_bytes(round, &mark)),
        }
    }

    /// Whether `vote` was signed with `key` for this ballot in `round`.
    #[must_use]
    pub fn is_voted(&self, round: &Round, vote: &Vote, key: &PublicKey) -> bool {
        key.verify(&self.signing_bytes(round, &vote.mark), &vote.signature)
            .is_ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vote {
    pub voter: NodeId,
    pub mark: Mark,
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
            mark: Mark::read(reader)?,
            signature: Signature::parse(reader.text("a vote")?)?,
        })
    }
}

fn write_votes(writer: &mut Writer, votes: &[Vote]) {
    writer.list(votes, |writer, vote| vote.write(writer));
}

fn read_votes(reader: &mut Reader<'_>) -> Result<Vec<Vote>, Malformed> {
    let votes = reader.list("the votes", Vote::read)?;
    // NOTE(ts): a repeated voter is ordered but not ascending, so it is
    // refused here as a second encoding of one proof.
    strictly_ascending(&votes, |vote| vote.voter, "votes are ordered by voter")?;
    Ok(votes)
}

/// The proof a strict entry carries: the votes, the record version they
/// decided, and the node list version and the round they were cast in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub record: RecordVersion,
    pub list: ListVersion,
    pub round: Round,
    votes: Vec<Vote>,
}

impl Decision {
    #[must_use]
    pub fn new(
        record: RecordVersion,
        list: ListVersion,
        round: Round,
        mut votes: Vec<Vote>,
    ) -> Self {
        votes.sort_by_key(|vote| vote.voter);
        Self {
            record,
            list,
            round,
            votes,
        }
    }

    #[must_use]
    pub fn votes(&self) -> &[Vote] {
        &self.votes
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.u64(self.record.0).u64(self.list.get());
        self.round.write(writer);
        write_votes(writer, &self.votes);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            record: RecordVersion(reader.u64("the record version")?),
            list: ListVersion::read(reader)?,
            round: Round::read(reader)?,
            votes: read_votes(reader)?,
        })
    }
}

/// One vote a voter cast: the change it agreed to as one version of one
/// record.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cast {
    pub ty: TypeName,
    pub subject: Subject,
    pub record: RecordVersion,
    pub change: Digest,
}

fn write_casts(writer: &mut Writer, casts: &[Cast]) {
    writer.list(casts, |writer, cast| {
        cast.ty.write(writer);
        cast.subject.write(writer);
        writer.u64(cast.record.0).text(&cast.change.to_string());
    });
}

/// A voter of the old list agreeing to a change of the list.
///
/// Its signature covers the votes it cast under the old list, so the new
/// voters know what it may have helped decide. Having signed, it signs
/// nothing more under the old list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub voter: NodeId,
    pub(crate) casts: Vec<Cast>,
    pub signature: Signature,
}

impl Outgoing {
    #[must_use]
    pub fn casts(&self) -> &[Cast] {
        &self.casts
    }

    fn write(&self, writer: &mut Writer) {
        writer.text(&self.voter.to_string());
        write_casts(writer, &self.casts);
        writer.text(&self.signature.to_string());
    }
}

/// A voter of the new list agreeing to a change of the list.
///
/// Neither this nor [`Outgoing`] has a [`Mark`]. No node signs them yet.
/// Unit 6 replaces both, and what it puts in their place has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Incoming {
    pub voter: NodeId,
    pub signature: Signature,
}

const OUTGOING: &str = "myko/list-change/old/1";

/// A change of an owner's node list, before anyone has signed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListProposal {
    pub owner: PrincipalId,
    /// The version this change replaces. The new list is the next version.
    pub from: ListVersion,
    pub nodes: NodeList,
}

impl ListProposal {
    fn start(&self, kind: &str) -> Writer {
        let mut writer = Writer::new(kind);
        writer
            .text(&self.owner.to_string())
            .u64(self.from.get())
            .text(&self.nodes.hash().to_string());
        writer
    }

    fn write_outgoing(writer: &mut Writer, voter: NodeId, casts: &[Cast]) {
        writer.text(&voter.to_string());
        write_casts(writer, casts);
    }

    fn incoming_bytes(&self, outgoing: &[Outgoing]) -> Vec<u8> {
        let mut writer = self.start("myko/list-change/new/1");
        writer.list(outgoing, |writer, old| old.write(writer));
        writer.finish()
    }

    /// An old voter's signature, over the change and the votes it cast under
    /// the old list.
    #[must_use]
    pub fn outgoing(&self, voter: NodeId, mut casts: Vec<Cast>, signer: &impl Signer) -> Outgoing {
        casts.sort();
        casts.dedup();
        let mut writer = self.start(OUTGOING);
        Self::write_outgoing(&mut writer, voter, &casts);
        let signature = signer.sign(writer.written());
        Outgoing {
            voter,
            casts,
            signature,
        }
    }

    /// A new voter's signature. It covers what every old signer carried, so a
    /// new voter cannot sign before it holds that.
    #[must_use]
    pub fn incoming(&self, voter: NodeId, outgoing: &[Outgoing], signer: &impl Signer) -> Incoming {
        let mut outgoing = outgoing.to_vec();
        outgoing.sort_by_key(|old| old.voter);
        Incoming {
            voter,
            signature: signer.sign(&self.incoming_bytes(&outgoing)),
        }
    }

    #[must_use]
    pub fn signed(self, mut outgoing: Vec<Outgoing>, mut incoming: Vec<Incoming>) -> ListChange {
        outgoing.sort_by_key(|old| old.voter);
        incoming.sort_by_key(|vote| vote.voter);
        ListChange {
            proposal: self,
            outgoing,
            incoming,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ListChangeRefused {
    #[error("the old list did not agree: {0}")]
    Old(MajorityRefused),
    #[error("the new list did not agree: {0}")]
    New(MajorityRefused),
}

/// A change of an owner's node list, signed by voters of the old list and of
/// the new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListChange {
    proposal: ListProposal,
    outgoing: Vec<Outgoing>,
    incoming: Vec<Incoming>,
}

impl ListChange {
    #[must_use]
    pub const fn proposal(&self) -> &ListProposal {
        &self.proposal
    }

    #[must_use]
    pub fn outgoing(&self) -> &[Outgoing] {
        &self.outgoing
    }

    /// Checks that a majority of the old list's voters and a majority of the
    /// new list's voters signed. `old` is the list at the version this change
    /// replaces.
    ///
    /// # Errors
    ///
    /// Refuses a change that either list did not agree to.
    pub fn verify(&self, old: &NodeList) -> Result<(), ListChangeRefused> {
        let mut writer = self.proposal.start(OUTGOING);
        let start = writer.len();
        old.tally(
            &self.outgoing,
            |signed| signed.voter,
            |signed, key| {
                writer.truncate(start);
                ListProposal::write_outgoing(&mut writer, signed.voter, &signed.casts);
                key.verify(writer.written(), &signed.signature).is_ok()
            },
        )
        .map_err(ListChangeRefused::Old)?;
        let message = self.proposal.incoming_bytes(&self.outgoing);
        self.proposal
            .nodes
            .tally(
                &self.incoming,
                |vote| vote.voter,
                |vote, key| key.verify(&message, &vote.signature).is_ok(),
            )
            .map_err(ListChangeRefused::New)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.proposal.owner.to_string())
            .u64(self.proposal.from.get());
        self.proposal.nodes.write(writer);
        writer.list(&self.outgoing, |writer, old| old.write(writer));
        writer.list(&self.incoming, |writer, new| {
            writer
                .text(&new.voter.to_string())
                .text(&new.signature.to_string());
        });
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let proposal = ListProposal {
            owner: PrincipalId::parse(reader.text("the owner")?)?,
            from: ListVersion::read(reader)?,
            nodes: NodeList::read(reader)?,
        };
        let outgoing = reader.list("the old signers", |reader| {
            let voter = NodeId::parse(reader.text("an old signer")?)?;
            let casts = reader.list("an old signer's votes", |reader| {
                Ok(Cast {
                    ty: TypeName::read(reader)?,
                    subject: Subject::read(reader)?,
                    record: RecordVersion(reader.u64("a record version")?),
                    change: Digest::parse(reader.text("a change hash")?)?,
                })
            })?;
            strictly_ascending(&casts, Clone::clone, "an old signer's votes are ordered")?;
            Ok(Outgoing {
                voter,
                casts,
                signature: Signature::parse(reader.text("an old signer's signature")?)?,
            })
        })?;
        strictly_ascending(&outgoing, |old| old.voter, "old signers are ordered")?;
        let incoming = reader.list("the new signers", |reader| {
            Ok(Incoming {
                voter: NodeId::parse(reader.text("a new signer")?)?,
                signature: Signature::parse(reader.text("a new signer's signature")?)?,
            })
        })?;
        strictly_ascending(&incoming, |new| new.voter, "new signers are ordered")?;
        Ok(Self {
            proposal,
            outgoing,
            incoming,
        })
    }
}
