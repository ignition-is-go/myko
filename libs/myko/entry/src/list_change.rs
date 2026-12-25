//! A change of the node list, and what the voters say for one.
//!
//! An added voter says that it is there. The voters in force say which
//! receipts they signed, so that no branch of a fork that was finished before
//! is given up after. Neither is a vote.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    bytes::{Malformed, Reader, Writer, read_option, strictly_ascending, write_option},
    content::Salt,
    hash::Digest,
    header::ChainHead,
    id::{DecisionId, EntryId, NodeId, PrincipalId, Root},
    key::{PublicKey, Signature, Signer},
    mark::{Mark, Marked},
    strict::{MajorityRefused, Member, NodeList, is_majority},
};

/// A voter of a new list says that it holds everything below, and reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Acceptance {
    pub voter: NodeId,
    pub mark: Marked,
    pub signature: Signature,
}

impl Acceptance {
    fn text(
        owner: PrincipalId,
        list: DecisionId,
        nodes: &NodeList,
        member: &Member,
        mark: &Marked,
    ) -> Vec<u8> {
        let mut writer = Writer::new("myko/acceptance/1");
        writer
            .text(&owner.to_string())
            .text(&list.to_string())
            .text(&nodes.hash().to_string())
            .text(&member.node.to_string())
            .text(&member.key.to_string());
        member.admission.write(&mut writer);
        mark.write_signed(&mut writer);
        writer.finish()
    }

    /// `member` accepts its place on `nodes`, which follows the list named
    /// `list`.
    #[must_use]
    pub fn sign(
        owner: PrincipalId,
        list: DecisionId,
        nodes: &NodeList,
        member: &Member,
        mark: Mark,
        signer: &impl Signer,
    ) -> Self {
        let mark = Marked::from(mark);
        Self {
            voter: member.node,
            mark,
            signature: signer.sign(&Self::text(owner, list, nodes, member, &mark)),
        }
    }

    /// Whether a voter of `nodes` signed this.
    #[must_use]
    pub fn is_signed(&self, owner: PrincipalId, list: DecisionId, nodes: &NodeList) -> bool {
        nodes.voter(&self.voter).is_some_and(|member| {
            let text = Self::text(owner, list, nodes, member, &self.mark);
            member.key.verify(&text, &self.signature).is_ok()
        })
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.text(&self.voter.to_string());
        self.mark.write(writer);
        writer.text(&self.signature.to_string());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            voter: NodeId::parse(reader.text("a voter")?)?,
            mark: Marked::read(reader)?,
            signature: Signature::parse(reader.text("an acceptance")?)?,
        })
    }
}

/// Which receipt a voter signed last under one root: the receipt, and the
/// heads that it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatedReceipts {
    salt: Salt,
    pub root: Root,
    /// `None` when the voter signed none under this root.
    pub receipt: Option<EntryId>,
    heads: Vec<ChainHead>,
}

impl StatedReceipts {
    /// Every head that the voter's receipts under `root` name and that no
    /// later one of them replaces.
    #[must_use]
    pub fn new(
        salt: Salt,
        root: Root,
        receipt: Option<EntryId>,
        mut heads: Vec<ChainHead>,
    ) -> Self {
        heads.sort();
        heads.dedup();
        Self {
            salt,
            root,
            receipt,
            heads,
        }
    }

    #[must_use]
    pub fn heads(&self) -> &[ChainHead] {
        &self.heads
    }

    fn hash(&self) -> Digest {
        let mut writer = Writer::new("myko/stated-receipts/1");
        self.write(&mut writer);
        Digest::of("myko/stated-receipts-hash/1", &writer.finish())
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.bytes(&self.salt.0).text(&self.root.to_string());
        write_option(writer, self.receipt.as_ref(), |receipt, writer| {
            writer.text(&receipt.to_string());
        });
        ChainHead::write_all(&self.heads, writer);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            salt: Salt::read(reader)?,
            root: Root::parse(reader.text("a root")?)?,
            receipt: read_option(reader, "a receipt", |reader| {
                EntryId::parse(reader.text("a receipt")?)
            })?,
            heads: {
                let heads = ChainHead::read_all(reader)?;
                strictly_ascending(&heads, |head| *head, "stated heads are ordered")?;
                heads
            },
        })
    }
}

/// A voter's statement of the receipts it signed under every root, for the
/// place right above one decision. It signs none until it holds that place
/// finished.
///
/// What it says of each root is hashed apart. So whoever reads one root sees
/// that part and no other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptStatement {
    pub voter: NodeId,
    parts: Vec<Digest>,
    pub mark: Marked,
    pub signature: Signature,
}

impl ReceiptStatement {
    fn text(
        owner: PrincipalId,
        below: DecisionId,
        voter: NodeId,
        parts: &[Digest],
        mark: &Marked,
    ) -> Vec<u8> {
        let mut writer = Writer::new("myko/receipt-statement/1");
        writer
            .text(&owner.to_string())
            .text(&below.to_string())
            .text(&voter.to_string());
        Self::write_parts(&mut writer, parts);
        mark.write_signed(&mut writer);
        writer.finish()
    }

    fn write_parts(writer: &mut Writer, parts: &[Digest]) {
        writer.list(parts, |writer, part| {
            writer.bytes(part.as_bytes());
        });
    }

    #[must_use]
    pub fn sign(
        owner: PrincipalId,
        below: DecisionId,
        voter: NodeId,
        stated: &[StatedReceipts],
        mark: Mark,
        signer: &impl Signer,
    ) -> Self {
        let mut parts: Vec<_> = stated.iter().map(StatedReceipts::hash).collect();
        parts.sort();
        let mark = Marked::from(mark);
        let signature = signer.sign(&Self::text(owner, below, voter, &parts, &mark));
        Self {
            voter,
            parts,
            mark,
            signature,
        }
    }

    /// Whether `key` signed this for the place right above `below`.
    #[must_use]
    pub fn is_signed(&self, owner: PrincipalId, below: DecisionId, key: &PublicKey) -> bool {
        let text = Self::text(owner, below, self.voter, &self.parts, &self.mark);
        key.verify(&text, &self.signature).is_ok()
    }

    /// Whether this says `stated`.
    #[must_use]
    pub fn says(&self, stated: &StatedReceipts) -> bool {
        self.parts.binary_search(&stated.hash()).is_ok()
    }

    /// This, as a decision holds it.
    #[must_use]
    pub const fn sealed(mut self) -> Self {
        self.mark = self.mark.sealed();
        self
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.text(&self.voter.to_string());
        Self::write_parts(writer, &self.parts);
        self.mark.write(writer);
        writer.text(&self.signature.to_string());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let voter = NodeId::parse(reader.text("a voter")?)?;
        let parts = reader.list("what a voter states", |reader| {
            Digest::of_bytes(reader.bytes("a part of it")?)
        })?;
        strictly_ascending(&parts, |part| *part, "what a voter states is ordered")?;
        Ok(Self {
            voter,
            parts,
            mark: Marked::read(reader)?,
            signature: Signature::parse(reader.text("a statement of receipts")?)?,
        })
    }

    /// Checks that a majority of the voters of `nodes` stated its receipts for
    /// the place right above `below`.
    pub(crate) fn verify_all(
        statements: &[Self],
        owner: PrincipalId,
        below: DecisionId,
        nodes: &NodeList,
    ) -> Result<(), MajorityRefused> {
        nodes.tally(
            statements,
            |stated| stated.voter,
            |stated, key| stated.is_signed(owner, below, key),
        )
    }
}

/// Reads marks that a decision holds. A mark would count the voter's
/// signatures for every reader, so a decision holds its hash alone.
pub fn all_sealed<'a>(marks: impl IntoIterator<Item = &'a Marked>) -> Result<(), Malformed> {
    if marks.into_iter().all(Marked::is_sealed) {
        Ok(())
    } else {
        Err(Malformed::Invalid("a decision holds the hash of a mark"))
    }
}

/// A change of the list: the new list, and what makes it valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListChange {
    pub nodes: NodeList,
    acceptances: Vec<Acceptance>,
    statements: Vec<ReceiptStatement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ListRefused {
    #[error("the added voter {0} did not accept its place on the new list")]
    NotAccepted(NodeId),
    #[error("{0} accepts a place that it does not hold as a voter")]
    AcceptedByAnother(NodeId),
    #[error("{0} accepts twice")]
    AcceptedTwice(NodeId),
    #[error("the acceptance of {0} is not for this list, or does not match its key")]
    BadAcceptance(NodeId),
    /// The proposer heard it. No proof shows that to anybody else.
    #[error("{0} has another admission by now than the new list names")]
    AdmissionReplaced(NodeId),
    #[error("{accepted} of the {voters} voters of the new list accepted, which is not a majority")]
    TooFewAccepted { accepted: usize, voters: usize },
    #[error("no majority of the voters in force stated its receipts: {0}")]
    NotStated(MajorityRefused),
    #[error("the receipts named are not the ones that the voters stated")]
    ReceiptsNotNamed,
    #[error("a change of the recovery keys needs the signature of one of them")]
    RecoveryKeys,
    #[error("a root has no part of this change of the list")]
    RootLeftOut,
}

impl ListChange {
    #[must_use]
    pub fn new(
        nodes: NodeList,
        mut acceptances: Vec<Acceptance>,
        statements: Vec<ReceiptStatement>,
    ) -> Self {
        acceptances.sort_by_key(|accepted| accepted.voter);
        for accepted in &mut acceptances {
            accepted.mark = accepted.mark.sealed();
        }
        let mut statements: Vec<_> = statements
            .into_iter()
            .map(ReceiptStatement::sealed)
            .collect();
        statements.sort_by_key(|stated| stated.voter);
        Self {
            nodes,
            acceptances,
            statements,
        }
    }

    /// The voters that accepted the new list.
    pub fn accepted_by(&self) -> impl Iterator<Item = NodeId> {
        self.acceptances.iter().map(|accepted| accepted.voter)
    }

    #[must_use]
    pub fn statements(&self) -> &[ReceiptStatement] {
        &self.statements
    }

    /// The voters of `nodes` that `old` does not name as they are now. Each of
    /// them has to accept.
    pub fn added<'a>(old: &'a NodeList, nodes: &'a NodeList) -> impl Iterator<Item = &'a Member> {
        nodes.members().iter().filter(|member| {
            member.roles.votes()
                && old
                    .member(&member.node)
                    .is_none_or(|was| (was.key, was.admission) != (member.key, member.admission))
        })
    }

    /// The first voter of `nodes` that keeps it from being decided on for good,
    /// when only the voters that pass `has_admission` have the admission that
    /// it names: one that is added, or any when too few are left to vote.
    #[must_use]
    pub fn left_out(
        old: &NodeList,
        nodes: &NodeList,
        has_admission: impl Fn(&Member) -> bool,
    ) -> Option<NodeId> {
        let voters = || nodes.members().iter().filter(|one| one.roles.votes());
        let left = voters().filter(|one| has_admission(one)).count();
        Self::added(old, nodes)
            .find(|one| !has_admission(one))
            .or_else(|| {
                voters().find(|one| !is_majority(left, nodes.voters()) && !has_admission(one))
            })
            .map(|one| one.node)
    }

    /// Whether these voters are enough of `nodes` to follow `old`.
    #[must_use]
    pub fn is_accepted(old: &NodeList, nodes: &NodeList, by: &BTreeSet<NodeId>) -> bool {
        is_majority(by.len(), nodes.voters())
            && Self::added(old, nodes).all(|member| by.contains(&member.node))
    }

    /// Checks this as the change right above `below` that follows `old`, the
    /// list named `list`. `beside` are the parts of this change for each root.
    ///
    /// # Errors
    ///
    /// Refuses it without the acceptances and the statements that it needs,
    /// and when the parts name other receipts than the statements.
    pub fn verify<'a>(
        &self,
        owner: PrincipalId,
        below: DecisionId,
        list: DecisionId,
        old: &NodeList,
        beside: impl IntoIterator<Item = (Root, &'a Beside)>,
    ) -> Result<(), ListRefused> {
        if old.recovery() != self.nodes.recovery() {
            return Err(ListRefused::RecoveryKeys);
        }
        let mut accepted = BTreeSet::new();
        for one in &self.acceptances {
            if self.nodes.voter(&one.voter).is_none() {
                return Err(ListRefused::AcceptedByAnother(one.voter));
            }
            if !accepted.insert(one.voter) {
                return Err(ListRefused::AcceptedTwice(one.voter));
            }
            if !one.is_signed(owner, list, &self.nodes) {
                return Err(ListRefused::BadAcceptance(one.voter));
            }
        }
        if let Some(absent) =
            Self::added(old, &self.nodes).find(|member| !accepted.contains(&member.node))
        {
            return Err(ListRefused::NotAccepted(absent.node));
        }
        if !is_majority(accepted.len(), self.nodes.voters()) {
            return Err(ListRefused::TooFewAccepted {
                accepted: accepted.len(),
                voters: self.nodes.voters(),
            });
        }
        ReceiptStatement::verify_all(&self.statements, owner, below, old)
            .map_err(ListRefused::NotStated)?;
        let mut named: BTreeMap<NodeId, Vec<Digest>> = self
            .statements
            .iter()
            .map(|stated| (stated.voter, Vec::new()))
            .collect();
        for (root, part) in beside {
            for (voter, stated) in &part.stated {
                if stated.root != root {
                    return Err(ListRefused::ReceiptsNotNamed);
                }
                named
                    .get_mut(voter)
                    .ok_or(ListRefused::ReceiptsNotNamed)?
                    .push(stated.hash());
            }
        }
        for stated in &self.statements {
            let mut parts = named.remove(&stated.voter).unwrap_or_default();
            parts.sort();
            if parts != stated.parts {
                return Err(ListRefused::ReceiptsNotNamed);
            }
        }
        Ok(())
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        self.nodes.write(writer);
        writer.list(&self.acceptances, |writer, accepted| accepted.write(writer));
        writer.list(&self.statements, |writer, stated| stated.write(writer));
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let nodes = NodeList::read(reader)?;
        let acceptances = reader.list("the acceptances", Acceptance::read)?;
        strictly_ascending(
            &acceptances,
            |accepted| accepted.voter,
            "acceptances are ordered by voter",
        )?;
        let statements = reader.list("the statements", ReceiptStatement::read)?;
        strictly_ascending(
            &statements,
            |stated| stated.voter,
            "statements are ordered by voter",
        )?;
        all_sealed(
            acceptances
                .iter()
                .map(|accepted| &accepted.mark)
                .chain(statements.iter().map(|stated| &stated.mark)),
        )?;
        Ok(Self {
            nodes,
            acceptances,
            statements,
        })
    }
}

/// The part of a change of the list that is for one root: the newest receipts
/// there that the voters stated. They bind every later voter as its own.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Beside {
    stated: Vec<(NodeId, StatedReceipts)>,
}

impl Beside {
    #[must_use]
    pub fn new(mut stated: Vec<(NodeId, StatedReceipts)>) -> Self {
        stated.sort_by_key(|(voter, _)| *voter);
        Self { stated }
    }

    /// What `voter` stated of its receipts under this root. `None` when it is
    /// not among those that stated them.
    #[must_use]
    pub fn stated_by(&self, voter: &NodeId) -> Option<&StatedReceipts> {
        self.stated
            .iter()
            .find(|(by, _)| by == voter)
            .map(|(_, stated)| stated)
    }

    /// The last receipt of each voter that stated one.
    pub fn receipts(&self) -> impl Iterator<Item = EntryId> {
        self.stated.iter().filter_map(|(_, stated)| stated.receipt)
    }

    /// The heads that the receipts name.
    pub fn heads(&self) -> impl Iterator<Item = &ChainHead> {
        self.stated.iter().flat_map(|(_, stated)| stated.heads())
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        write_stated(writer, &self.stated);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        read_stated(reader).map(|stated| Self { stated })
    }
}

pub fn write_stated(writer: &mut Writer, stated: &[(NodeId, StatedReceipts)]) {
    writer.list(stated, |writer, (voter, stated)| {
        writer.text(&voter.to_string());
        stated.write(writer);
    });
}

pub fn read_stated(reader: &mut Reader<'_>) -> Result<Vec<(NodeId, StatedReceipts)>, Malformed> {
    let stated = reader.list("the receipts stated", |reader| {
        Ok((
            NodeId::parse(reader.text("a voter")?)?,
            StatedReceipts::read(reader)?,
        ))
    })?;
    strictly_ascending(
        &stated,
        |(voter, _)| *voter,
        "the receipts stated are ordered by voter",
    )?;
    Ok(stated)
}
