//! The standing function, written plainly. It reads the whole kept set for
//! every question and keeps nothing between two of them, so it has no order
//! to remember. A node's own, faster answer is tested against it.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Act, Beside, ChainHead, ChainId, Content, DecisionId, Durable, EntryId, Grant, Holder, NodeId,
    NodeList, PrincipalId, PublicKey, RecordId, RecordVersion, Root, Sequence, Statement, WallTime,
};

use super::{
    Admission, Body, DecisionPlace, Footing, Kept, Owner, Said, Standing, View, admit, answer,
    footing, judge, link, principal,
};

/// How each entry of `kept` stands at `now`, on a node that never held two
/// changes for one list.
#[must_use]
pub fn standing<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    now: WallTime,
) -> BTreeMap<EntryId, Standing> {
    standing_on(kept, &BTreeMap::new(), now)
}

/// How each entry of `kept` stands at `now`, on a node that holds to `next` as
/// the change that follows each list.
///
/// The answer depends on the set alone: the same entries in any order give
/// the same map. An entry of a chain whose first entry is not in the set has
/// no known key, and is left out.
#[must_use]
pub fn standing_on<'a>(
    kept: impl IntoIterator<Item = &'a Durable>,
    next: &BTreeMap<DecisionId, DecisionId>,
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
        linked: BTreeSet::new(),
        in_chain: BTreeSet::new(),
        permitted: BTreeSet::new(),
        next: next.clone(),
        words: Vec::new(),
        places: BTreeMap::new(),
    };
    let set = set.link_all().permit_all();
    set.kept
        .values()
        .map(|kept| (kept.id, answer(&set, kept, &judge(&set, kept, now))))
        .collect()
}

/// A kept set, the entries of it that are linked, and those that are in
/// their chain and permitted.
struct Set {
    kept: BTreeMap<EntryId, Kept>,
    linked: BTreeSet<EntryId>,
    in_chain: BTreeSet<EntryId>,
    permitted: BTreeSet<EntryId>,
    /// The change that follows each list.
    next: BTreeMap<DecisionId, DecisionId>,
    /// What the permitted entries show of decisions.
    words: Vec<Word>,
    /// Where each of those decisions lies, once everything is permitted.
    places: BTreeMap<DecisionId, DecisionPlace>,
}

/// One entry's word on a decision.
struct Word {
    owner: PrincipalId,
    decision: DecisionId,
    list: DecisionId,
    below: DecisionId,
    root: Root,
    last_in_root: DecisionId,
}

impl Set {
    /// Links entries by number, since an entry needs the one before it.
    fn link_all(mut self) -> Self {
        let mut order: Vec<(Sequence, EntryId)> = self
            .kept
            .values()
            .map(|kept| (kept.number, kept.id))
            .collect();
        order.sort_unstable();
        for (_, id) in order {
            if self
                .kept
                .get(&id)
                .is_some_and(|kept| link(&self, kept).is_ok())
            {
                self.linked.insert(id);
            }
        }
        self
    }

    /// Permits linked entries until no more can be. Permission asks only
    /// whether other entries are permitted, and one more never takes another
    /// out, so the order the entries are tried in plays no part.
    fn permit_all(mut self) -> Self {
        loop {
            let mut grew = false;
            for id in self.linked.clone() {
                let Some(kept) = self.kept.get(&id) else {
                    continue;
                };
                if self.permitted.contains(&id) {
                    continue;
                }
                match admit(&self, kept) {
                    Admission::Unnamed(_) => {}
                    Admission::Not(_) => grew |= self.in_chain.insert(id),
                    Admission::Permitted => {
                        self.in_chain.insert(id);
                        self.permitted.insert(id);
                        grew = true;
                        // The first that is held stays.
                        if let Some(word) = self.kept.get(&id).and_then(|kept| self.word(kept)) {
                            if self.kept.get(&id).is_some_and(changes_the_list) {
                                self.next.entry(word.list).or_insert(word.decision);
                            }
                            self.words.push(word);
                        }
                    }
                }
            }
            if !grew {
                self.places = self
                    .words
                    .iter()
                    .map(|word| (word.decision, self.place_among(word)))
                    .collect();
                return self;
            }
        }
    }

    /// What `kept` shows of a decision.
    fn word(&self, kept: &Kept) -> Option<Word> {
        let owner = super::owner(self, &kept.root).ok()?.id;
        let backing = kept.backing()?;
        Some(Word {
            owner,
            decision: kept.decision(owner)?,
            list: backing.proof.list,
            below: backing.below,
            root: kept.root,
            last_in_root: match &kept.body {
                Body::Read(Content::Decided(decided)) => decided.leaf.last_in_root,
                Body::Read(Content::Change(change)) => change.authority.decision()?.last_in_root,
                _ => return None,
            },
        })
    }

    /// Where the decision of `shown` lies. What the change of the list leads
    /// down to in any way counts, and what a whole way leaves out does not.
    fn place_among(&self, shown: &Word) -> DecisionPlace {
        let list = shown.list;
        let Some(next) = self.next.get(&list).copied() else {
            return DecisionPlace::InForce;
        };
        let mut below = BTreeSet::from([next]);
        loop {
            let more: BTreeSet<DecisionId> = self
                .words
                .iter()
                .filter(|word| word.list == list && below.contains(&word.decision))
                .flat_map(|word| [word.below, word.last_in_root])
                .filter(|down| *down != list && !below.contains(down))
                .collect();
            if more.is_empty() {
                break;
            }
            below.extend(more);
        }
        if below.contains(&shown.decision) {
            return DecisionPlace::InForce;
        }
        let of = |decision: &DecisionId| {
            let decision = *decision;
            self.words
                .iter()
                .filter(move |word| word.decision == decision)
        };
        let founding = DecisionId::founding(&shown.owner);
        let leaves_out = |root: Option<Root>| {
            Self::is_whole(next, list, founding, |at| {
                let word = of(at).find(|word| root.is_none_or(|root| word.root == root))?;
                let down = root.map_or(word.below, |_| word.last_in_root);
                Some((word.list, down))
            })
        };
        if leaves_out(None) || of(&shown.decision).any(|word| leaves_out(Some(word.root))) {
            DecisionPlace::OffTheLine
        } else {
            DecisionPlace::Unknown(next)
        }
    }

    /// Whether every decision under `list` is held on the way down from `next`
    /// that `step` takes.
    fn is_whole(
        next: DecisionId,
        list: DecisionId,
        founding: DecisionId,
        step: impl Fn(&DecisionId) -> Option<(DecisionId, DecisionId)>,
    ) -> bool {
        let mut at = next;
        loop {
            if at == list || at == founding {
                return true;
            }
            match step(&at) {
                None => return false,
                Some((of, _)) if of != list => return true,
                Some((_, down)) => at = down,
            }
        }
    }

    fn linked(&self) -> impl Iterator<Item = &Kept> {
        self.kept
            .values()
            .filter(|kept| self.linked.contains(&kept.id))
    }

    fn permitted(&self) -> impl Iterator<Item = &Kept> {
        self.kept
            .values()
            .filter(|kept| self.permitted.contains(&kept.id))
    }

    /// The permitted entries that carry a decision of `record`.
    fn decisions<'a>(
        &'a self,
        record: &'a RecordId,
    ) -> impl Iterator<Item = (EntryId, RecordVersion)> + 'a {
        self.permitted().filter_map(|kept| {
            let Body::Read(Content::Change(change)) = &kept.body else {
                return None;
            };
            let decision = change.authority.decision()?;
            (RecordId::new(kept.root, &change.ty, &change.subject) == *record)
                .then_some((kept.id, decision.version))
        })
    }

    fn statements(&self) -> impl Iterator<Item = (&Kept, &Statement)> {
        self.permitted()
            .filter_map(|kept| Some((kept, kept.statement()?)))
    }
}

impl View for Set {
    fn kept(&self, id: &EntryId) -> Option<&Kept> {
        self.kept.get(id)
    }

    fn is_linked(&self, id: &EntryId) -> bool {
        self.linked.contains(id)
    }

    fn is_permitted(&self, id: &EntryId) -> bool {
        self.permitted.contains(id)
    }

    fn founding(&self, root: &Root) -> Option<&Kept> {
        self.permitted().find(|kept| kept.founds == Some(*root))
    }

    fn lists(&self, owner: &PrincipalId) -> Vec<(DecisionId, &NodeList)> {
        let Some(Body::Read(Content::FoundPrincipal(founding))) = self
            .founding(&Root::Principal(*owner))
            .map(|kept| &kept.body)
        else {
            return Vec::new();
        };
        let mut lists = vec![(DecisionId::founding(owner), &founding.nodes)];
        while let Some(next) = lists.last().and_then(|(name, _)| self.next.get(name)) {
            let nodes = self
                .permitted()
                .filter(|kept| kept.root == Root::Principal(*owner))
                .find_map(|kept| match &kept.body {
                    Body::Read(Content::Decided(decided)) if decided.decision() == *next => {
                        kept.list()
                    }
                    _ => None,
                });
            match nodes {
                Some(nodes) => lists.push((*next, nodes)),
                None => break,
            }
        }
        lists
    }

    fn next_list(&self, list: &DecisionId) -> Option<DecisionId> {
        self.next.get(list).copied()
    }

    fn lies(&self, decision: &DecisionId) -> DecisionPlace {
        self.places
            .get(decision)
            .copied()
            .unwrap_or(DecisionPlace::InForce)
    }

    fn is_known_under(&self, list: &DecisionId, root: &Root) -> bool {
        self.words
            .iter()
            .filter(|word| word.list == *list && word.root == *root)
            .any(|word| self.lies(&word.decision) == DecisionPlace::InForce)
    }

    fn beside(&self, root: &Root, decision: &DecisionId) -> Option<&Beside> {
        self.permitted()
            .filter(|kept| kept.root == *root)
            .find_map(|kept| match &kept.body {
                Body::Read(Content::Decided(decided)) => match &decided.leaf.act {
                    Act::Beside(beside) if decided.decision() == *decision => Some(beside),
                    _ => None,
                },
                _ => None,
            })
    }

    fn key_removals(&self, key: &PublicKey) -> Vec<EntryId> {
        self.permitted()
            .filter(|kept| {
                kept.key_removal()
                    .is_some_and(|removal| removal.key == *key)
            })
            .map(|kept| kept.id)
            .collect()
    }

    fn footing(&self, root: &Root) -> Footing {
        footing(self, root)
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

    fn is_named(&self, root: &Root, key: &PublicKey) -> bool {
        let node = NodeId::of_first_key(key);
        let lists = |of: &Owner<'_>| of.members().any(|member| member.key == *key);
        let votes = |of: &Owner<'_>| of.voters().any(|member| member.key == *key);
        super::owner(self, root).is_ok_and(|owner| lists(&owner))
            || self
                .statements()
                .filter(|(kept, _)| kept.root == *root)
                .any(|(_, statement)| match statement {
                    Statement::ActsFor(acts) => acts.node == node,
                    Statement::Grant(Grant { holder, .. }) => match holder {
                        Holder::Node(holder) => *holder == node,
                        Holder::Principal(holder) => {
                            principal(self, holder).is_ok_and(|holder| lists(&holder))
                        }
                    },
                    Statement::LendingAccepted(accepted) => {
                        match self.kept.get(&accepted.lending).and_then(Kept::statement) {
                            Some(Statement::Lending(lending)) => {
                                lending.node == node
                                    || principal(self, &lending.lender)
                                        .is_ok_and(|lender| votes(&lender))
                            }
                            _ => false,
                        }
                    }
                    Statement::NodeKey(_) | Statement::Lending(_) | Statement::Removal(_) => false,
                })
    }

    fn fork_point(&self, chain: &ChainId) -> Option<Sequence> {
        let mut seen = BTreeSet::new();
        self.linked()
            .filter(|kept| kept.chain == *chain)
            .filter(|kept| !seen.insert(kept.number))
            .map(|kept| kept.number)
            .min()
    }

    fn has_twin(&self, kept: &Kept) -> bool {
        self.linked().any(|other| {
            other.chain == kept.chain && other.number == kept.number && other.id != kept.id
        })
    }

    fn waiting(&self, root: &Root, key: &PublicKey) -> Vec<EntryId> {
        self.kept
            .values()
            .filter(|kept| kept.root == *root && kept.key == *key)
            .filter(|kept| {
                kept.removes().is_some() && !self.permitted.contains(&kept.id)
                    || kept.is_hidden() && !self.in_chain.contains(&kept.id)
            })
            .map(|kept| kept.id)
            .collect()
    }

    fn words(&self, said: &Said, end: Option<Sequence>) -> Vec<ChainHead> {
        let Said { from, to, .. } = *said;
        let mut heads: Vec<(Sequence, ChainHead)> = self
            .permitted()
            .filter(|kept| kept.chain == said.signer && end.is_none_or(|end| kept.number < end))
            .filter_map(|kept| Some((kept.number, kept.receipt()?)))
            .filter(|(_, receipt)| receipt.list == said.list)
            .filter_map(|(number, receipt)| Some((number, *receipt.head_in(&said.chain)?)))
            .collect();
        heads.sort_unstable();
        let mut words: Vec<ChainHead> = Vec::new();
        for (_, head) in heads {
            if words.last().is_none_or(|last| last.number < head.number) {
                words.push(head);
            }
        }
        words.retain(|head| head.number >= from);
        let end = words.iter().position(|head| head.number >= to);
        words.truncate(end.map_or(words.len(), |end| end.saturating_add(1)));
        words
    }

    fn receipts_from(&self, chain: &ChainId, number: Sequence) -> Vec<EntryId> {
        self.permitted()
            .filter(|kept| {
                matches!(
                    &kept.body,
                    Body::Read(Content::Receipt(receipt)) if receipt
                        .heads()
                        .iter()
                        .any(|head| head.chain == *chain && head.number >= number)
                )
            })
            .map(|kept| kept.id)
            .collect()
    }

    fn namings(&self, signer: &ChainId, removal: &EntryId) -> Vec<EntryId> {
        self.permitted()
            .filter(|kept| kept.chain == *signer)
            .filter(|kept| {
                kept.receipt()
                    .is_some_and(|receipt| receipt.removals().contains(removal))
            })
            .map(|kept| kept.id)
            .collect()
    }

    fn hidden_in(&self, root: &Root, key: &PublicKey) -> Option<EntryId> {
        self.kept
            .values()
            .filter(|kept| kept.root == *root && kept.key == *key && kept.is_hidden())
            .filter(|kept| self.in_chain.contains(&kept.id))
            .min_by_key(|kept| (kept.number, kept.id))
            .map(|kept| kept.id)
    }

    fn newest_version(&self, record: &RecordId) -> Option<RecordVersion> {
        self.decisions(record)
            .filter(|(id, _)| {
                self.kept
                    .get(id)
                    .is_some_and(|kept| super::place_of(self, kept) == DecisionPlace::InForce)
            })
            .map(|(_, version)| version)
            .max()
    }

    fn carriers(&self, record: &RecordId, version: RecordVersion) -> Vec<EntryId> {
        self.decisions(record)
            .filter(|(_, decided)| *decided == version)
            .map(|(id, _)| id)
            .collect()
    }
}

/// Whether `kept` carries a change of the list, or a part of one.
fn changes_the_list(kept: &Kept) -> bool {
    matches!(
        &kept.body,
        Body::Read(Content::Decided(decided))
            if matches!(decided.leaf.act, Act::List(_) | Act::Beside(_))
    )
}
