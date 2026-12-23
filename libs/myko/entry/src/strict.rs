//! Designated nodes and the proof that a majority of them agreed.
//!
//! A strict record is one subject with one line of versions. A vote signs a
//! ballot that names the record, its next version, the node list version and
//! a hash of the change. So a voter that signs two changes at one version has
//! proved its own fault, and every vote says which list it was cast under.

use std::{collections::BTreeSet, num::NonZeroU64};

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    hash::Digest,
    id::{NodeId, PrincipalId, Root},
    key::{PublicKey, Signature, Signer},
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

/// The version of one strict record that a decision makes current.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordVersion(pub u64);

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
        self.0.iter().find(|member| member.node == *node)
    }

    #[must_use]
    pub fn voters(&self) -> usize {
        self.0.iter().filter(|member| member.roles.votes()).count()
    }

    /// Checks that a majority of this list's voters signed `ballot`.
    ///
    /// # Errors
    ///
    /// Refuses a vote from a node that is not a voter, a node that votes
    /// twice, a signature that does not match, and fewer than a majority.
    pub fn verify_majority(&self, ballot: &Ballot, votes: &[Vote]) -> Result<(), MajorityRefused> {
        let message = ballot.signing_bytes();
        self.tally(
            votes
                .iter()
                .map(|vote| (vote.voter, message.as_slice(), vote.signature)),
        )
    }

    fn tally<'m>(
        &self,
        votes: impl IntoIterator<Item = (NodeId, &'m [u8], Signature)>,
    ) -> Result<(), MajorityRefused> {
        let mut signed = BTreeSet::new();
        for (voter, message, signature) in votes {
            let member = self
                .member(&voter)
                .filter(|member| member.roles.votes())
                .ok_or(MajorityRefused::NotAVoter(voter))?;
            if !signed.insert(voter) {
                return Err(MajorityRefused::VotedTwice(voter));
            }
            member
                .key
                .verify(message, &signature)
                .map_err(|_| MajorityRefused::BadSignature(voter))?;
        }
        let eligible = self.voters();
        if is_majority(signed.len(), eligible) {
            Ok(())
        } else {
            Err(MajorityRefused::Minority {
                signed: signed.len(),
                voters: eligible,
            })
        }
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
}

/// What a voter signs: one change to one version of one record, under one
/// version of the node list.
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
    #[must_use]
    pub fn signing_bytes(&self) -> Vec<u8> {
        let mut writer = Writer::new("myko/vote/1");
        writer
            .text(&self.owner.to_string())
            .text(&self.root.to_string());
        self.ty.write(&mut writer);
        self.subject.write(&mut writer);
        writer
            .u64(self.record.0)
            .u64(self.list.get())
            .text(&self.change.to_string());
        writer.finish()
    }

    #[must_use]
    pub fn vote(&self, voter: NodeId, signer: &impl Signer) -> Vote {
        Vote {
            voter,
            signature: signer.sign(&self.signing_bytes()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vote {
    pub voter: NodeId,
    pub signature: Signature,
}

fn write_votes(writer: &mut Writer, votes: &[Vote]) {
    writer.list(votes, |writer, vote| {
        writer
            .text(&vote.voter.to_string())
            .text(&vote.signature.to_string());
    });
}

fn read_votes(reader: &mut Reader<'_>) -> Result<Vec<Vote>, Malformed> {
    let votes = reader.list("the votes", |reader| {
        Ok(Vote {
            voter: NodeId::parse(reader.text("a voter")?)?,
            signature: Signature::parse(reader.text("a vote")?)?,
        })
    })?;
    // NOTE(ts): a repeated voter is ordered but not ascending, so it is
    // refused here as a second encoding of one proof.
    strictly_ascending(&votes, |vote| vote.voter, "votes are ordered by voter")?;
    Ok(votes)
}

/// The proof a strict entry carries: the votes, the record version they
/// decided and the node list version they were cast under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub record: RecordVersion,
    pub list: ListVersion,
    votes: Vec<Vote>,
}

impl Decision {
    #[must_use]
    pub fn new(record: RecordVersion, list: ListVersion, mut votes: Vec<Vote>) -> Self {
        votes.sort_by_key(|vote| vote.voter);
        Self {
            record,
            list,
            votes,
        }
    }

    #[must_use]
    pub fn votes(&self) -> &[Vote] {
        &self.votes
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.u64(self.record.0).u64(self.list.get());
        write_votes(writer, &self.votes);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            record: RecordVersion(reader.u64("the record version")?),
            list: ListVersion::read(reader)?,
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

    fn outgoing_bytes(&self, voter: NodeId, casts: &[Cast]) -> Vec<u8> {
        let mut writer = self.start("myko/list-change/old/1");
        writer.text(&voter.to_string());
        write_casts(&mut writer, casts);
        writer.finish()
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
        let signature = signer.sign(&self.outgoing_bytes(voter, &casts));
        Outgoing {
            voter,
            casts,
            signature,
        }
    }

    /// A new voter's signature. It covers what every old signer carried, so a
    /// new voter cannot sign before it holds that.
    #[must_use]
    pub fn incoming(&self, voter: NodeId, outgoing: &[Outgoing], signer: &impl Signer) -> Vote {
        let mut outgoing = outgoing.to_vec();
        outgoing.sort_by_key(|old| old.voter);
        Vote {
            voter,
            signature: signer.sign(&self.incoming_bytes(&outgoing)),
        }
    }

    #[must_use]
    pub fn signed(self, mut outgoing: Vec<Outgoing>, mut incoming: Vec<Vote>) -> ListChange {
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
    incoming: Vec<Vote>,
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
        let messages: Vec<_> = self
            .outgoing
            .iter()
            .map(|signed| self.proposal.outgoing_bytes(signed.voter, &signed.casts))
            .collect();
        old.tally(
            self.outgoing
                .iter()
                .zip(&messages)
                .map(|(signed, message)| (signed.voter, message.as_slice(), signed.signature)),
        )
        .map_err(ListChangeRefused::Old)?;
        let message = self.proposal.incoming_bytes(&self.outgoing);
        self.proposal
            .nodes
            .tally(
                self.incoming
                    .iter()
                    .map(|vote| (vote.voter, message.as_slice(), vote.signature)),
            )
            .map_err(ListChangeRefused::New)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer
            .text(&self.proposal.owner.to_string())
            .u64(self.proposal.from.get());
        self.proposal.nodes.write(writer);
        writer.list(&self.outgoing, |writer, old| old.write(writer));
        write_votes(writer, &self.incoming);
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
        Ok(Self {
            proposal,
            outgoing,
            incoming: read_votes(reader)?,
        })
    }
}
