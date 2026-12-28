//! The standing function, written plainly. It reads the whole kept set for
//! every question and keeps nothing between two of them, so it has no order
//! to remember. A node's own, faster answer is tested against it.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ChainHead, ChainId, Content, Durable, EntryId, Grant, Holder, NodeId, NodeList, PrincipalId,
    PublicKey, RecordId, RecordVersion, Root, Sequence, Session, Statement, WallTime,
};

use super::{
    Admission, Kept, Named, Standing, View, admit, answer, judge, link, principal,
    session::person_of,
};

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
    let openings = openings(&durables);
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
    };
    let set = set.link_all().permit_all();
    set.kept
        .values()
        .map(|kept| (kept.id, answer(&set, kept, &judge(&set, kept, now))))
        .collect()
}

/// The key and the root of each chain that an entry of `kept` opens. A
/// session opens the chains of its key, so their first entry may be missing.
pub fn openings(kept: &[&Durable]) -> BTreeMap<ChainId, (PublicKey, Root)> {
    let mut openings: BTreeMap<_, _> = kept
        .iter()
        .filter_map(|durable| Some((durable.header().chain(), durable.header().opening()?)))
        .collect();
    loop {
        let known = openings.len();
        if kept
            .iter()
            .all(|durable| openings.contains_key(&durable.header().chain()))
        {
            return openings;
        }
        for durable in kept {
            if let Some(opening) = openings.get(&durable.header().chain()) {
                openings.extend(Kept::of(durable, *opening).openings());
            }
        }
        if openings.len() == known {
            return openings;
        }
    }
}

/// A kept set, the entries of it that are linked, and those that are in
/// their chain and permitted.
struct Set {
    kept: BTreeMap<EntryId, Kept>,
    linked: BTreeSet<EntryId>,
    in_chain: BTreeSet<EntryId>,
    permitted: BTreeSet<EntryId>,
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
                    }
                }
            }
            if !grew {
                return self;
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
            let super::Body::Read(Content::Change(change)) = &kept.body else {
                return None;
            };
            let decision = change.authority.decision()?;
            (RecordId::new(kept.root, &change.ty, &change.subject) == *record)
                .then_some((kept.id, decision.record))
        })
    }

    /// Whether a permitted statement under `root` accepts the proof in `id`.
    fn is_vouched(&self, root: &Root, id: &EntryId) -> bool {
        self.proofs_accepted(id)
            .iter()
            .any(|by| self.kept.get(by).is_some_and(|by| by.root == *root))
    }

    fn statements(&self) -> impl Iterator<Item = (&Kept, &Statement)> {
        self.permitted()
            .filter_map(|kept| Some((kept, kept.statement()?)))
    }

    fn sessions(&self, under: &Root) -> impl Iterator<Item = &Session> {
        self.statements()
            .filter_map(|(kept, statement)| match statement {
                Statement::Session(session) if kept.root == *under => Some(session),
                _ => None,
            })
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

    fn removals_said(&self, statement: &EntryId) -> Vec<EntryId> {
        self.kept
            .values()
            .filter(|kept| kept.removes() == Some(*statement))
            .map(|kept| kept.id)
            .collect()
    }

    fn is_named(&self, root: &Root, key: &PublicKey) -> bool {
        let node = NodeId::of_first_key(key);
        let lists = |nodes: &NodeList| nodes.members().iter().any(|member| member.key == *key);
        let votes = |nodes: &NodeList| {
            nodes
                .members()
                .iter()
                .any(|member| member.key == *key && member.roles.votes())
        };
        super::owner(self, root).is_ok_and(|owner| lists(owner.nodes))
            || self
                .statements()
                .filter(|(kept, _)| kept.root == *root)
                .any(|(_, statement)| match statement {
                    Statement::ActsFor(acts) => acts.node == node,
                    Statement::Grant(Grant { holder, .. }) => match holder {
                        Holder::Node(holder) => *holder == node,
                        Holder::Principal(holder) => {
                            principal(self, holder).is_some_and(|founding| lists(&founding.nodes))
                        }
                    },
                    Statement::LendingAccepted(accepted) => {
                        match self.kept.get(&accepted.lending).and_then(Kept::statement) {
                            Some(Statement::Lending(lending)) => {
                                lending.node == node
                                    || principal(self, &lending.lender)
                                        .is_some_and(|founding| votes(&founding.nodes))
                            }
                            _ => false,
                        }
                    }
                    Statement::Login(login) => principal(self, &login.principal)
                        .is_some_and(|founding| lists(&founding.nodes)),
                    Statement::SignInPage(page) => page.node == node,
                    Statement::NodeKey(_)
                    | Statement::Lending(_)
                    | Statement::Removal(_)
                    | Statement::IssuerKeys(_)
                    | Statement::ProofAccepted(_)
                    | Statement::Session(_) => false,
                })
            || super::owner(self, root).is_ok_and(|owner| {
                let of_owner = Root::Principal(owner.id);
                self.sessions(&of_owner).any(|session| {
                    session.terms.key == *key && (*root == of_owner || session.terms.reaches(root))
                })
            })
    }

    fn proofs_accepted(&self, entry: &EntryId) -> Vec<EntryId> {
        self.statements()
            .filter(|(_, statement)| {
                matches!(
                    statement,
                    Statement::ProofAccepted(accepted) if accepted.entry == *entry
                )
            })
            .map(|(kept, _)| kept.id)
            .collect()
    }

    fn same_session(&self, session: &EntryId) -> Vec<EntryId> {
        let Some((under, Statement::Session(session))) = self
            .kept
            .get(session)
            .and_then(|kept| Some((kept.root, kept.statement()?)))
        else {
            return Vec::new();
        };
        self.statements()
            .filter(|(kept, statement)| {
                kept.root == under
                    && matches!(statement, Statement::Session(other) if other.terms == session.terms)
            })
            .map(|(kept, _)| kept.id)
            .collect()
    }

    fn is_browsed(&self, chain: &ChainId) -> bool {
        self.permitted
            .iter()
            .filter_map(|id| self.kept.get(id))
            .any(|kept| kept.chain == *chain && kept.used_session().is_some())
    }

    fn is_key_forked(&self, key: &PublicKey) -> bool {
        self.linked()
            .any(|kept| kept.key == *key && self.has_twin(kept))
    }

    fn session_keys(&self, owner: &PrincipalId, person: &PrincipalId) -> Vec<PublicKey> {
        self.sessions(&Root::Principal(*owner))
            .filter(|session| person_of(self, session) == Some(*person))
            .map(|session| session.terms.key)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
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

    fn words(
        &self,
        signer: &ChainId,
        chain: &ChainId,
        from: Sequence,
        to: Sequence,
    ) -> Vec<ChainHead> {
        let fork = self.fork_point(signer);
        let mut said: Vec<(Sequence, ChainHead)> = self
            .permitted()
            .filter(|kept| kept.chain == *signer && fork.is_none_or(|fork| kept.number < fork))
            .filter_map(|kept| Some((kept.number, *kept.receipt()?.head_in(chain)?)))
            .collect();
        said.sort_unstable();
        let mut words: Vec<ChainHead> = Vec::new();
        for (_, head) in said {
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
                    super::Body::Read(Content::Receipt(receipt)) if receipt
                        .heads()
                        .iter()
                        .any(|head| head.chain == *chain && head.number >= number)
                )
            })
            .map(|kept| kept.id)
            .collect()
    }

    fn namings(&self, signer: &ChainId, named: &Named) -> Vec<EntryId> {
        self.permitted()
            .filter(|kept| kept.chain == *signer)
            .filter(|kept| {
                kept.receipt()
                    .is_some_and(|receipt| Named::all_in(receipt).any(|one| one == *named))
            })
            .map(|kept| kept.id)
            .collect()
    }

    fn hidden_in(&self, root: &Root, key: &PublicKey) -> Option<EntryId> {
        self.all_hidden_in(root, key).first().copied()
    }

    fn all_hidden_in(&self, root: &Root, key: &PublicKey) -> Vec<EntryId> {
        let mut hidden: Vec<(Sequence, EntryId)> = self
            .kept
            .values()
            .filter(|kept| kept.root == *root && kept.key == *key && kept.is_hidden())
            .filter(|kept| self.in_chain.contains(&kept.id))
            .map(|kept| (kept.number, kept.id))
            .collect();
        hidden.sort_unstable();
        hidden.into_iter().map(|(_, id)| id).collect()
    }

    fn vouched_hidden_in(&self, root: &Root, key: &PublicKey) -> Vec<EntryId> {
        let mut hidden = self.all_hidden_in(root, key);
        hidden.retain(|id| self.is_vouched(root, id));
        hidden
    }

    fn vouched_waiting(&self, root: &Root, key: &PublicKey) -> Vec<EntryId> {
        let mut waiting = self.waiting(root, key);
        waiting.retain(|id| self.is_vouched(root, id));
        waiting.sort_by_key(|id| (self.kept.get(id).map(|kept| kept.number), *id));
        waiting
    }

    fn newest_version(&self, record: &RecordId) -> Option<RecordVersion> {
        self.decisions(record).map(|(_, version)| version).max()
    }

    fn carriers(&self, record: &RecordId, version: RecordVersion) -> Vec<EntryId> {
        self.decisions(record)
            .filter(|(_, decided)| *decided == version)
            .map(|(id, _)| id)
            .collect()
    }
}
