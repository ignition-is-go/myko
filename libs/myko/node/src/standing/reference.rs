//! The standing function, written plainly. It reads the whole kept set for
//! every question and keeps nothing between two of them, so it has no order
//! to remember. A node's own, faster answer is tested against it.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ChainHead, ChainId, Content, Durable, EntryId, Holder, NodeId, PrincipalId, PublicKey, Root,
    Sequence, Statement, WallTime,
};

use super::{Kept, Standing, View, admit, judge, principal};

/// How each entry of `kept` stands at `now`.
///
/// The answer depends on the set alone: the same entries in any order give
/// the same map. An entry of a chain whose first entry is not in the set has
/// no known key, and is left out.
#[must_use]
pub fn standing<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
) -> BTreeMap<EntryId, Standing> {
    let durables: Vec<&Durable> = kept.into_iter().collect();
    let openings: BTreeMap<ChainId, (PublicKey, Root)> = durables
        .iter()
        .filter_map(|durable| Some((durable.header().chain(), durable.header().opening()?)))
        .collect();
    let set = Set {
        kept: durables
            .iter()
            .filter_map(|durable| {
                let opening = openings.get(&durable.header().chain())?;
                Some((durable.header().id(), Kept::of(durable, *opening)))
            })
            .collect(),
        admitted: BTreeSet::new(),
    };
    let set = set.admit_all();
    set.kept
        .values()
        .map(|kept| (kept.id, judge(&set, kept, now).standing))
        .collect()
}

/// A kept set and the entries of it that are admitted.
struct Set {
    kept: BTreeMap<EntryId, Kept>,
    admitted: BTreeSet<EntryId>,
}

impl Set {
    /// Admits entries until no more can be. Admission asks only whether
    /// other entries are admitted, and one more admitted entry never takes
    /// another out, so the order the entries are tried in plays no part.
    /// They are tried by number, since an entry needs the one before it.
    fn admit_all(mut self) -> Self {
        let mut order: Vec<(Sequence, EntryId)> = self
            .kept
            .values()
            .map(|kept| (kept.number, kept.id))
            .collect();
        order.sort_unstable();
        loop {
            let mut grew = false;
            for (_, id) in &order {
                let admissible = !self.admitted.contains(id)
                    && self
                        .kept
                        .get(id)
                        .is_some_and(|kept| admit(&self, kept).is_ok());
                if admissible {
                    self.admitted.insert(*id);
                    grew = true;
                }
            }
            if !grew {
                return self;
            }
        }
    }

    fn admitted(&self) -> impl Iterator<Item = &Kept> {
        self.kept
            .values()
            .filter(|kept| self.admitted.contains(&kept.id))
    }

    fn statements(&self) -> impl Iterator<Item = (&Kept, &Statement)> {
        self.admitted()
            .filter_map(|kept| Some((kept, kept.statement()?)))
    }
}

impl View for Set {
    fn kept(&self, id: &EntryId) -> Option<&Kept> {
        self.kept.get(id)
    }

    fn is_admitted(&self, id: &EntryId) -> bool {
        self.admitted.contains(id)
    }

    fn founding(&self, root: &Root) -> Option<&Kept> {
        self.admitted().find(|kept| kept.founds == Some(*root))
    }

    fn grants_to(&self, root: &Root, holder: &PrincipalId) -> Vec<EntryId> {
        self.statements()
            .filter(|(kept, statement)| {
                kept.root == *root
                    && matches!(
                        statement,
                        Statement::Grant(grant) if grant.holder == Holder::Principal(*holder)
                    )
            })
            .map(|(kept, _)| kept.id)
            .collect()
    }

    fn acceptances_of(&self, lending: &EntryId) -> Vec<EntryId> {
        self.statements()
            .filter(|(_, statement)| {
                matches!(
                    statement,
                    Statement::LendingAccepted(accepted) if accepted.lending == *lending
                )
            })
            .map(|(kept, _)| kept.id)
            .collect()
    }

    fn removals_of(&self, statement: &EntryId) -> Vec<EntryId> {
        self.statements()
            .filter(|(_, removal)| {
                matches!(
                    removal,
                    Statement::Removal(removal)
                        if removal.removes == myko_entry::Removed::Statement(*statement)
                )
            })
            .map(|(kept, _)| kept.id)
            .collect()
    }

    fn names(&self, root: &Root, node: &NodeId) -> bool {
        self.statements()
            .filter(|(kept, _)| kept.root == *root)
            .any(|(_, statement)| match statement {
                Statement::ActsFor(acts) => acts.node == *node,
                Statement::Lending(lending) => lending.node == *node,
                Statement::Grant(grant) => match grant.holder {
                    Holder::Node(holder) => holder == *node,
                    Holder::Principal(holder) => principal(self, &holder)
                        .is_some_and(|founding| founding.nodes.member(node).is_some()),
                },
                Statement::NodeKey(_) | Statement::LendingAccepted(_) | Statement::Removal(_) => {
                    false
                }
            })
    }

    fn fork_point(&self, chain: &ChainId) -> Option<Sequence> {
        let mut seen = BTreeSet::new();
        self.admitted()
            .filter(|kept| kept.chain == *chain)
            .filter(|kept| !seen.insert(kept.number))
            .map(|kept| kept.number)
            .min()
    }

    fn has_twin(&self, kept: &Kept) -> bool {
        self.admitted().any(|other| {
            other.chain == kept.chain && other.number == kept.number && other.id != kept.id
        })
    }

    fn counted_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        let fork = self.fork_point(signer);
        self.admitted()
            .filter(|kept| kept.chain == *signer && fork.is_none_or(|fork| kept.number < fork))
            .filter_map(|kept| {
                let head = kept
                    .receipt()?
                    .heads()
                    .iter()
                    .find(|head| head.chain == *chain)?;
                Some((kept.number, *head))
            })
            .max_by_key(|(number, _)| *number)
            .map(|(_, head)| head)
    }

    fn receipts_naming(&self, chain: &ChainId) -> Vec<EntryId> {
        self.admitted()
            .filter(|kept| {
                matches!(
                    &kept.body,
                    super::Body::Read(Content::Receipt(receipt))
                        if receipt.heads().iter().any(|head| head.chain == *chain)
                )
            })
            .map(|kept| kept.id)
            .collect()
    }
}
