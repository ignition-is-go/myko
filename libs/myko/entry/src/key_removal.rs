//! The removal of a key under one root.
//!
//! Two branches of one key can each have receipts, and one signature cannot
//! order them. So the removal of a key is a decision. It names the last
//! accepted entry of each branch, and everything after them is cut.

use std::collections::BTreeMap;

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    entry::{Delivery, Unverified},
    header::{ChainHead, Place, Sequence},
    id::{ChainId, DecisionId, EntryId, NodeId, PrincipalId, Root},
    key::PublicKey,
    list_change::{ReceiptStatement, StatedReceipts, all_sealed, read_stated, write_stated},
    strict::{MajorityRefused, NodeList, is_majority},
};

/// What a removal promises about the work that was finished before it. A
/// reader treats both alike. The word decides what the voters demand and what
/// the owner is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cut {
    /// The cut covers every receipt that there is.
    KeepsFinished,
    /// The cut is where the owner put it, and this is each receipted entry
    /// that it leaves out.
    Here(Vec<ChainHead>),
}

/// The removal of `key` under the root of its leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRemoval {
    pub key: PublicKey,
    pub cut: Cut,
    /// The last accepted entry of each branch. None cuts the whole chain.
    last: Vec<ChainHead>,
    statements: Vec<ReceiptStatement>,
    stated: Vec<(NodeId, StatedReceipts)>,
    /// The entries that lead to the last ones, so that a node that lacks them
    /// is not left waiting.
    entries: Vec<Delivery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RemovalRefused {
    #[error("no majority of the voters in force stated its receipts: {0}")]
    NotStated(MajorityRefused),
    #[error("the removal does not show what {0} stated for this root")]
    NotShown(NodeId),
    #[error("the last entries are not of the chain of this key under this root")]
    OtherChain,
    #[error("an entry that the removal brings is not of this chain, or not signed by its key")]
    BadEntry(EntryId),
    #[error("the entries that lead to {} do not come with the removal", .0.entry)]
    EntriesMissing(ChainHead),
    #[error("the cut leaves out {}, which has a receipt", .0.entry)]
    CutsFinished(ChainHead),
    #[error("the removal does not list exactly the receipted entries that it cuts")]
    NotListed,
}

/// The entries of one chain that a removal brings, by id.
struct Brought(BTreeMap<EntryId, (Sequence, Option<EntryId>)>);

impl Brought {
    fn of(entries: &[Delivery], chain: ChainId, key: &PublicKey) -> Result<Self, RemovalRefused> {
        entries
            .iter()
            .map(|delivery| {
                let header = delivery.header();
                let bad = RemovalRefused::BadEntry(header.id());
                let previous = match &header.fields().place {
                    Place::First { .. } => None,
                    Place::Next(link) => Some(link.previous()),
                    Place::Transient { .. } => return Err(bad),
                };
                let is_sound = header.chain() == chain
                    && Unverified::from(delivery.clone()).verify(key).is_ok();
                header
                    .number()
                    .filter(|_| is_sound)
                    .map(|number| (header.id(), (number, previous)))
                    .ok_or(bad)
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// The entry at `number` on the branch that ends in `last`. `None` when
    /// the entries that lead there are not all brought.
    fn at(&self, last: &ChainHead, number: Sequence) -> Option<EntryId> {
        let mut at = (last.entry, last.number);
        while at.1 > number {
            let (_, previous) = self.0.get(&at.0).filter(|(is, _)| *is == at.1)?;
            at = ((*previous)?, at.1.previous()?);
        }
        (at.1 == number).then_some(at.0)
    }
}

impl KeyRemoval {
    /// Removes `key`, leaving what is up to `last` on each branch. `stated`
    /// are the voters' statements, each with its part for the root.
    #[must_use]
    pub fn new(
        key: PublicKey,
        cut: Cut,
        mut last: Vec<ChainHead>,
        mut stated: Vec<(ReceiptStatement, StatedReceipts)>,
        entries: Vec<Delivery>,
    ) -> Self {
        last.sort();
        last.dedup();
        stated.sort_by_key(|(statement, _)| statement.voter);
        let (statements, stated): (Vec<_>, Vec<_>) = stated
            .into_iter()
            .map(|(statement, stated)| {
                let voter = statement.voter;
                (statement.sealed(), (voter, stated))
            })
            .unzip();
        let cut = match cut {
            Cut::KeepsFinished => Cut::KeepsFinished,
            Cut::Here(mut left_out) => {
                left_out.sort();
                left_out.dedup();
                Cut::Here(left_out)
            }
        };
        Self {
            key,
            cut,
            last,
            statements,
            stated,
            entries,
        }
    }

    /// The last accepted entry of each branch.
    #[must_use]
    pub fn last(&self) -> &[ChainHead] {
        &self.last
    }

    /// The entries that come with it.
    #[must_use]
    pub fn entries(&self) -> &[Delivery] {
        &self.entries
    }

    /// Checks this as a change right above `below`, with the voters `nodes`
    /// in force. `bound` are the heads that changes of the list below name.
    ///
    /// # Errors
    ///
    /// Refuses it without the statements of a majority, without the entries
    /// that lead to the cut, and when the cut does not keep its word.
    pub fn verify(
        &self,
        owner: PrincipalId,
        root: Root,
        below: DecisionId,
        nodes: &NodeList,
        bound: &[ChainHead],
    ) -> Result<(), RemovalRefused> {
        let chain = ChainId::of(&self.key, &root);
        if self.last.iter().any(|last| last.chain != chain) {
            return Err(RemovalRefused::OtherChain);
        }
        ReceiptStatement::verify_all(&self.statements, owner, below, nodes)
            .map_err(RemovalRefused::NotStated)?;
        for statement in &self.statements {
            let is_shown = self.stated.iter().any(|(voter, stated)| {
                *voter == statement.voter && stated.root == root && statement.says(stated)
            });
            if !is_shown {
                return Err(RemovalRefused::NotShown(statement.voter));
            }
        }
        let brought = Brought::of(&self.entries, chain, &self.key)?;
        self.verify_lead(&brought, nodes, chain)?;
        let mut left_out = Vec::new();
        for head in self
            .stated
            .iter()
            .flat_map(|(_, stated)| stated.heads())
            .chain(bound)
            .filter(|head| head.chain == chain)
        {
            if !self.covers(&brought, head)? {
                left_out.push(*head);
            }
        }
        left_out.sort();
        left_out.dedup();
        match &self.cut {
            Cut::KeepsFinished => left_out
                .first()
                .map_or(Ok(()), |head| Err(RemovalRefused::CutsFinished(*head))),
            Cut::Here(listed) if *listed == left_out => Ok(()),
            Cut::Here(_) => Err(RemovalRefused::NotListed),
        }
    }

    /// Whether `head` is on a branch that is kept, and not after its last
    /// entry.
    fn covers(&self, brought: &Brought, head: &ChainHead) -> Result<bool, RemovalRefused> {
        for last in self.last.iter().filter(|last| last.number >= head.number) {
            let at = brought
                .at(last, head.number)
                .ok_or(RemovalRefused::EntriesMissing(*last))?;
            if at == head.entry {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Checks that whoever lacks the last entries gets them from here: what a
    /// majority did not receipt is brought.
    fn verify_lead(
        &self,
        brought: &Brought,
        nodes: &NodeList,
        chain: ChainId,
    ) -> Result<(), RemovalRefused> {
        for last in &self.last {
            let missing = RemovalRefused::EntriesMissing(*last);
            let mut held: Vec<_> = self
                .stated
                .iter()
                .filter_map(|(_, stated)| {
                    stated
                        .heads()
                        .iter()
                        .filter(|head| head.chain == chain && head.number <= last.number)
                        .filter(|head| brought.at(last, head.number) == Some(head.entry))
                        .map(|head| head.number)
                        .max()
                })
                .collect();
            held.sort_by(|left, right| right.cmp(left));
            let by_a_majority = held
                .iter()
                .enumerate()
                .find(|(at, _)| is_majority(at.saturating_add(1), nodes.voters()))
                .map(|(_, number)| *number);
            let from = by_a_majority
                .and_then(Sequence::next)
                .or_else(|| by_a_majority.is_none().then_some(Sequence::FIRST));
            // NOTE(ts): no number follows the last one, and then the majority
            // holds everything.
            let Some(from) = from.filter(|from| *from <= last.number) else {
                continue;
            };
            let first = brought.at(last, from).ok_or(missing)?;
            if !brought.0.contains_key(&first) {
                return Err(missing);
            }
        }
        Ok(())
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.text(&self.key.to_string());
        match &self.cut {
            Cut::KeepsFinished => {
                writer.tag(1);
            }
            Cut::Here(left_out) => ChainHead::write_all(left_out, writer.tag(2)),
        }
        ChainHead::write_all(&self.last, writer);
        writer.list(&self.statements, |writer, stated| stated.write(writer));
        write_stated(writer, &self.stated);
        writer.list(&self.entries, |writer, entry| {
            writer.bytes(&entry.encode());
        });
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let heads = |reader: &mut Reader<'_>| {
            let heads = ChainHead::read_all(reader)?;
            strictly_ascending(&heads, |head| *head, "the heads of a removal are ordered")?;
            Ok(heads)
        };
        let key = PublicKey::parse(reader.text("the key")?)?;
        let cut = match reader.tag("the cut")? {
            1 => Cut::KeepsFinished,
            2 => Cut::Here(heads(reader)?),
            tag => return Err(Malformed::UnknownTag { what: "cut", tag }),
        };
        let last = heads(reader)?;
        let statements = reader.list("the statements", ReceiptStatement::read)?;
        strictly_ascending(
            &statements,
            |stated| stated.voter,
            "statements are ordered by voter",
        )?;
        all_sealed(statements.iter().map(|stated| &stated.mark))?;
        let stated = read_stated(reader)?;
        let entries = reader.list("the entries of the cut", |reader| {
            Unverified::decode(reader.bytes("an entry of the cut")?).map(Unverified::delivery)
        })?;
        Ok(Self {
            key,
            cut,
            last,
            statements,
            stated,
            entries,
        })
    }
}
