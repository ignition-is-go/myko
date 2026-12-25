//! The removal of a key under one root.
//!
//! Two branches of one key can each have receipts, and one signature cannot
//! order them. So the removal of a key is a decision. It names the last
//! accepted entry of each branch by its hash, and everything after them is cut.
//! The entries travel as any others do. Whoever judges a removal holds them.

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    header::ChainHead,
    id::{ChainId, DecisionId, NodeId, PrincipalId, Root},
    key::PublicKey,
    list_change::{ReceiptStatement, StatedReceipts, all_sealed, read_stated, write_stated},
    strict::{MajorityRefused, NodeList},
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
}

/// The chains as whoever judges a removal holds them.
pub trait Chains {
    /// Whether the entry `ancestor` is `head` or one that it links back to.
    /// `None` when the entry that `head` names is not held with every one
    /// before it.
    fn leads_to(&self, head: &ChainHead, ancestor: &ChainHead) -> Option<bool>;

    fn holds(&self, head: &ChainHead) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RemovalRefused {
    #[error("no majority of the voters in force stated its receipts: {0}")]
    NotStated(MajorityRefused),
    #[error("the removal does not show what {0} stated for this root")]
    NotShown(NodeId),
    #[error("the last entries are not of the chain of this key under this root")]
    OtherChain,
    /// It cannot be judged here yet. Nothing says that it is not valid.
    #[error("the entries that lead to {} are not held", .0.entry)]
    EntriesMissing(ChainHead),
    #[error("the cut leaves out {}, which has a receipt", .0.entry)]
    CutsFinished(ChainHead),
    #[error("the removal has no part for the root of the owner itself")]
    OwnRootLeftOut,
    #[error("the removal does not list exactly the receipted entries that it cuts")]
    NotListed,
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
        }
    }

    /// The last accepted entry of each branch.
    #[must_use]
    pub fn last(&self) -> &[ChainHead] {
        &self.last
    }

    /// Checks this as a change right above `below`, with the voters `nodes`
    /// in force. `bound` are the heads that changes of the list below name.
    ///
    /// # Errors
    ///
    /// Refuses it without the statements of a majority, and when the cut does
    /// not keep its word. Says which entries are missing when `chains` does not
    /// hold what the cut names, since nobody can judge it without them.
    pub fn verify(
        &self,
        owner: PrincipalId,
        root: Root,
        below: DecisionId,
        nodes: &NodeList,
        bound: &[ChainHead],
        chains: &dyn Chains,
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
        if let Some(last) = self.last.iter().find(|last| !chains.holds(last)) {
            return Err(RemovalRefused::EntriesMissing(*last));
        }
        let mut left_out = Vec::new();
        for head in self
            .stated
            .iter()
            .flat_map(|(_, stated)| stated.heads())
            .chain(bound)
            .filter(|head| head.chain == chain)
        {
            if !self.covers(chains, head)? {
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
    fn covers(&self, chains: &dyn Chains, head: &ChainHead) -> Result<bool, RemovalRefused> {
        for last in &self.last {
            match chains.leads_to(last, head) {
                Some(true) => return Ok(true),
                Some(false) => {}
                None => return Err(RemovalRefused::EntriesMissing(*last)),
            }
        }
        Ok(false)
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
        Ok(Self {
            key,
            cut,
            last,
            statements,
            stated,
        })
    }
}
