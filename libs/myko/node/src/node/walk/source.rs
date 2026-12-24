//! What a source answers to an ask.
//!
//! It works out everything from the ask and from what it holds, and keeps
//! nothing about the asker. What it gives is judged by the statements that
//! stand here now.

use std::{
    collections::{BTreeMap, BTreeSet},
    iter::Peekable,
    sync::Arc,
};

use myko_entry::{
    ActsBy, Ask, ChainHead, ChainId, Delivery, Digest, EntityRef, EntryId, Holder, NodeId, Part,
    PublicKey, Reply, Root, Scope, Sequence, Signer, Statement, Subject, Wanted, encode_refs,
};
use myko_journal::{Journal, JournalError};

use super::{change_of, is_of, may_read};
use crate::{node::Node, standing::Kept, tree::Members};

/// Whom a source answers.
struct Asker<'a> {
    key: &'a PublicKey,
    /// What the source itself may read now. It passes on nothing else of
    /// what it holds but what it wrote, so a node whose grant was withdrawn
    /// stops serving what it still has.
    own: &'a [Part],
}

/// How an asker's part looks to the source.
struct Served {
    part: Part,
    members: Option<Arc<Members>>,
    /// Whether the asker means the same by the part: its members are this
    /// node's, and it has the history of each.
    same: bool,
    /// The number up to which the asker has the part, for the chains it
    /// lists.
    upto: BTreeMap<ChainId, Option<Sequence>>,
    /// Whether it has it up to its tips in the chains it does not list.
    rest: bool,
}

impl Served {
    fn has(&self, kept: &Kept) -> bool {
        static NONE: BTreeSet<EntityRef> = BTreeSet::new();
        let members = self
            .members
            .as_ref()
            .map_or(&NONE, |members| &members.these);
        is_of(kept, &self.part, members)
    }

    /// The number up to which the asker has the part in `chain`, when its
    /// tip there is `tip`.
    fn front(&self, chain: &ChainId, tip: Option<Sequence>) -> Option<Sequence> {
        match self.upto.get(chain) {
            Some(number) => *number,
            None if self.rest => tip,
            None => None,
        }
    }
}

/// The entries of one chain that an asker has.
struct Known {
    /// It has every entry up to this number.
    upto: Option<Sequence>,
    /// Past a fork, the entries it has.
    past: BTreeSet<EntryId>,
}

/// The deliveries of one reply, up to the room there is for them.
struct Page {
    entries: Vec<Vec<u8>>,
    listed: BTreeSet<EntryId>,
    space: usize,
}

impl Page {
    const fn new(space: usize) -> Self {
        Self {
            entries: Vec::new(),
            listed: BTreeSet::new(),
            space,
        }
    }

    /// Adds a delivery. Answers no when there is no space, and there is
    /// always room for the first, so every reply gets the asker further.
    fn push(&mut self, id: EntryId, bytes: Vec<u8>) -> bool {
        if self.listed.contains(&id) {
            return true;
        }
        if !self.entries.is_empty() && bytes.len() > self.space {
            return false;
        }
        self.add(id, bytes);
        true
    }

    /// As [`Page::push`], for deliveries that are of use only together.
    fn push_all(&mut self, all: Vec<(EntryId, Vec<u8>)>) -> bool {
        let new: Vec<_> = all
            .into_iter()
            .filter(|(id, _)| !self.listed.contains(id))
            .collect();
        let size: usize = new.iter().map(|(_, bytes)| bytes.len()).sum();
        if !self.entries.is_empty() && size > self.space {
            return false;
        }
        for (id, bytes) in new {
            self.add(id, bytes);
        }
        true
    }

    fn add(&mut self, id: EntryId, bytes: Vec<u8>) {
        self.space = self.space.saturating_sub(bytes.len());
        self.listed.insert(id);
        self.entries.push(bytes);
    }

    const fn has_room(&self) -> bool {
        self.entries.is_empty() || self.space > 0
    }
}

type Line<'a> = Peekable<Box<dyn Iterator<Item = (Sequence, EntryId)> + 'a>>;

impl<J: Journal, S: Signer> Node<J, S> {
    /// What the node with `key` may read under `root`, by the statements that
    /// stand at this node now. Empty when it may read nothing.
    #[must_use]
    pub fn readable(&self, root: &Root, key: &PublicKey) -> Vec<Part> {
        let Ok(owner) = self.engine.owner(root) else {
            return Vec::new();
        };
        if owner
            .nodes
            .members()
            .iter()
            .any(|member| member.key == *key)
        {
            return vec![Part::All];
        }
        let node = NodeId::of_first_key(key);
        let through = self.engine.granted_through(root, key);
        let mut parts: Vec<_> = self
            .engine
            .speaking(root, &node)
            .into_iter()
            .chain(through.into_iter().map(|(id, _)| id))
            .filter_map(|id| match self.engine.statement(&id)? {
                Statement::Grant(grant) => Some(Part::Of(grant.scope.clone()).plain()),
                Statement::ActsFor(_) | Statement::Lending(_) => Some(Part::All),
                _ => None,
            })
            .collect();
        parts.sort();
        parts.dedup();
        parts
    }

    /// Answers what the node that signs with `asker` asks, in about `space`
    /// bytes of entries. The connection must have proved that key.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. An ask this node does not
    /// grant is not an error, and its answer does not say why.
    pub fn serve(
        &mut self,
        asker: &PublicKey,
        ask: &[u8],
        space: usize,
    ) -> Result<Vec<u8>, JournalError> {
        self.expire()?;
        let reply = match Ask::decode(ask) {
            Ok(ask) => self.answer(asker, &ask, space)?,
            Err(_) => Reply::Nothing,
        };
        Ok(reply.encode())
    }

    fn answer(&self, asker: &PublicKey, ask: &Ask, space: usize) -> Result<Reply, JournalError> {
        let root = *ask.root();
        if !self.serves(&root) {
            return Ok(Reply::Nothing);
        }
        let theirs = self.readable(&root, asker);
        let own = self.readable(&root, &self.key());
        if theirs.is_empty() {
            return Ok(Reply::Nothing);
        }
        let may = |part: &Part| may_read(&theirs, part);
        let to = Asker {
            key: asker,
            own: &own,
        };
        match ask {
            Ask::Entries {
                bare, tips, parts, ..
            } => {
                let mut seen = BTreeSet::new();
                let parts: Vec<_> = parts
                    .iter()
                    .filter(|wanted| may(&wanted.part) && seen.insert(&wanted.part))
                    .collect();
                self.give(&root, &to, *bare, tips, &parts, space)
            }
            Ask::Named {
                parts,
                lacks,
                rests,
                ..
            } => {
                let mut seen = BTreeSet::new();
                let parts: Vec<_> = parts
                    .iter()
                    .filter(|(part, _)| may(part) && seen.insert(part))
                    .collect();
                self.give_named(&root, &to, &parts, lacks, rests, space)
            }
            Ask::Members { start, after, .. } => {
                let part = Part::Under(start.clone());
                if !may(&part) || !may_read(&own, &part) {
                    return Ok(Reply::Nothing);
                }
                let all = self.tree.under(root, start);
                let mut left = space;
                let mut members = Vec::new();
                let mut more = false;
                let from = after
                    .as_ref()
                    .map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
                for one in all
                    .these
                    .range::<EntityRef, _>((from, std::ops::Bound::Unbounded))
                {
                    let size = encode_refs(&[&BTreeSet::from([one.clone()])]).len();
                    if !members.is_empty() && size > left {
                        more = true;
                        break;
                    }
                    left = left.saturating_sub(size);
                    members.push(one.clone());
                }
                Ok(Reply::Members { members, more })
            }
        }
    }

    fn served(&self, root: &Root, part: &Part) -> Served {
        Served {
            part: part.clone(),
            members: match part {
                Part::Under(start) => Some(self.tree.under(*root, start)),
                _ => None,
            },
            same: true,
            upto: BTreeMap::new(),
            rest: true,
        }
    }

    /// Whether `kept` is a statement that names the asker. The asker is
    /// given it whatever it asks for, since it says what the asker may do.
    fn is_about(&self, kept: &Kept, asker: &PublicKey) -> bool {
        let node = NodeId::of_first_key(asker);
        match kept.statement() {
            Some(Statement::Grant(grant)) => match &grant.holder {
                Holder::Node(holder) => *holder == node,
                Holder::Principal(principal) => {
                    self.engine.principal(principal).is_some_and(|founding| {
                        let mut members = founding.nodes.members().iter();
                        members.any(|member| member.key == *asker)
                    })
                }
            },
            Some(Statement::ActsFor(acts)) => acts.node == node,
            Some(Statement::Lending(lending)) => lending.node == node,
            _ => false,
        }
    }

    /// Whether this node passes on the content of `kept`.
    fn passes_on(&self, kept: &Kept, own: &[Part]) -> bool {
        change_of(kept).is_none()
            || kept.key == self.key()
            || own.iter().any(|right| is_of(kept, right, &BTreeSet::new()))
    }

    /// The bytes of `id` for the asker: whole when it is of a part it asked
    /// for, and its header otherwise.
    fn delivery(
        &self,
        id: &EntryId,
        asker: &Asker<'_>,
        parts: &[Served],
    ) -> Result<Option<Vec<u8>>, JournalError> {
        let whole = self.engine.kept(id).is_some_and(|kept| {
            self.passes_on(kept, asker.own)
                && (parts.iter().any(|part| part.has(kept)) || self.is_about(kept, asker.key))
        });
        Ok(self.journal.entry(id)?.map(|record| {
            let durable = record.durable().clone();
            if whole { durable } else { durable.withhold() }.stored_bytes()
        }))
    }

    /// What of `chain` an asker has that lists `tips` of it.
    fn known(&self, chain: &ChainId, tips: &[EntryId]) -> Known {
        let tips = tips.iter().filter_map(|id| self.engine.kept(id));
        let fork = self.engine.fork_point(chain);
        let below = |number: Sequence| fork.is_none_or(|fork| number < fork);
        let mut known = Known {
            upto: None,
            past: BTreeSet::new(),
        };
        for tip in tips {
            let mut at = Some(tip);
            while let Some(entry) = at {
                if below(entry.number) {
                    known.upto = known.upto.max(Some(entry.number));
                    break;
                }
                if !known.past.insert(entry.id) {
                    break;
                }
                at = entry.before.as_ref().and_then(|id| self.engine.kept(id));
            }
        }
        known
    }

    /// The chains an asker of `parts` is told of: those with a statement or
    /// a receipt, those with something of a part, and those it named an
    /// entry of, which it holds already.
    fn relevant(
        &self,
        root: &Root,
        parts: &[Served],
        tips: &BTreeMap<ChainId, Vec<EntryId>>,
    ) -> BTreeSet<ChainId> {
        let named: BTreeSet<ChainId> = self.engine.chains_under(root).into_iter().collect();
        if parts.iter().any(|served| served.part == Part::All) {
            return named;
        }
        let mut chains = self.walks.stating.get(root).cloned().unwrap_or_default();
        self.walks.chains(root, &Part::Evidence, &mut chains);
        for served in parts {
            // NOTE(ts): who may ask for what an entity contains may read
            // every entity, so it is told of every chain with one.
            let part = match &served.part {
                Part::Under(_) => &Part::Of(Scope::Root),
                part => part,
            };
            if let Part::These(these) = part {
                for entity in these {
                    let one = Part::subject(&entity.ty, &Subject::Entity(entity.id.clone()));
                    self.walks.chains(root, &one, &mut chains);
                }
            } else {
                self.walks.chains(root, part, &mut chains);
            }
        }
        // NOTE(ts): a receipt may name an entry past a fork, and a number says
        // nothing of those. The asker gets the headers of such a chain.
        chains.extend(
            self.engine
                .reported(root)
                .map(|head| head.chain)
                .filter(|chain| self.engine.fork_point(chain).is_some()),
        );
        chains.extend(
            tips.iter()
                .filter(|(_, ids)| ids.iter().any(|id| self.engine.is_linked(id)))
                .map(|(chain, _)| *chain),
        );
        chains.intersection(&named).copied().collect()
    }

    /// The entries of a part in `chain` past `after`, by number.
    fn part_line<'a>(
        &'a self,
        root: &Root,
        served: &'a Served,
        chain: ChainId,
        after: Option<Sequence>,
    ) -> Line<'a> {
        let line: Box<dyn Iterator<Item = (Sequence, EntryId)>> = match &served.part {
            Part::All => Box::new(self.engine.line(&chain, after)),
            Part::Under(_) => Box::new(
                self.engine
                    .line(&chain, after)
                    .filter(|(_, id)| self.engine.kept(id).is_some_and(|kept| served.has(kept))),
            ),
            Part::These(these) => {
                let all: BTreeSet<_> = these
                    .iter()
                    .flat_map(|entity| {
                        let one = Part::subject(&entity.ty, &Subject::Entity(entity.id.clone()));
                        self.walks
                            .line(root, &one, chain, after)
                            .collect::<Vec<_>>()
                    })
                    .collect();
                Box::new(all.into_iter())
            }
            part => Box::new(self.walks.line(root, part, chain, after)),
        };
        line.peekable()
    }

    fn give(
        &self,
        root: &Root,
        asker: &Asker<'_>,
        bare: bool,
        tips: &[(ChainId, EntryId)],
        parts: &[&Wanted],
        space: usize,
    ) -> Result<Reply, JournalError> {
        let mut moved = Vec::new();
        let mut whole = Vec::new();
        let served: Vec<_> = parts
            .iter()
            .map(|wanted| {
                let mut served = Served {
                    upto: wanted.upto.iter().copied().collect(),
                    rest: wanted.rest,
                    ..self.served(root, &wanted.part)
                };
                let same = served
                    .members
                    .as_ref()
                    .is_none_or(|members| wanted.members == Some(members.digest));
                served.same = same && !wanted.joining;
                if let (false, Part::Under(start)) = (same, &wanted.part) {
                    moved.push(start.clone());
                } else if may_read(asker.own, &wanted.part)
                    && self.gaps(root, &wanted.part).is_empty()
                {
                    whole.push(wanted.part.clone());
                }
                served
            })
            .collect();
        let mut listed: BTreeMap<ChainId, Vec<EntryId>> = BTreeMap::new();
        for (chain, entry) in tips {
            listed.entry(*chain).or_default().push(*entry);
        }
        let mut page = Page::new(space);
        let mut upto = Vec::new();
        let mut heads = Vec::new();
        let mut more = false;
        if bare {
            // NOTE(ts): both, whatever the room. An asker that has the one
            // without the other can judge nothing, and asks the same again.
            for id in self.engine.foundings(root) {
                if let Some(record) = self.journal.entry(&id)? {
                    page.add(id, record.durable().stored_bytes());
                }
            }
        }
        let relevant = self.relevant(root, &served, &listed);
        for chain in &relevant {
            if !page.has_room() {
                more = true;
                break;
            }
            let ids = listed.get(chain).map_or(&[][..], Vec::as_slice);
            let known: Vec<_> = ids
                .iter()
                .filter(|id| {
                    self.engine.is_linked(id)
                        && self
                            .engine
                            .kept(id)
                            .is_some_and(|kept| kept.chain == *chain)
                })
                .copied()
                .collect();
            if known.is_empty() && !ids.is_empty() {
                heads.extend(self.heads(chain));
                continue;
            }
            let known = self.known(chain, &known);
            let through = self.give_chain(root, asker, *chain, &known, &served, &mut page)?;
            let last = self.last_unforked(chain);
            let sure = match through {
                Ok(()) => last,
                Err(cut) => cut.previous().min(last),
            };
            upto.extend(sure.and_then(|number| self.head_at(chain, number)));
            if through.is_err() {
                more = true;
                break;
            }
        }
        if !more {
            // NOTE(ts): a receipt names chains that hold nothing for the
            // asker. It is told that it lacks nothing of them either.
            upto.extend(
                self.engine
                    .reported(root)
                    .filter(|head| {
                        !relevant.contains(&head.chain)
                            && self.engine.is_linked(&head.entry)
                            && Some(head.number) <= self.last_unforked(&head.chain)
                    })
                    .copied(),
            );
        }
        Ok(Reply::Entries {
            entries: page.entries,
            whole,
            upto,
            moved,
            heads,
            more,
        })
    }

    fn head_at(&self, chain: &ChainId, number: Sequence) -> Option<ChainHead> {
        Some(ChainHead {
            chain: *chain,
            number,
            entry: *self.engine.at(chain, number).first()?,
        })
    }

    fn heads(&self, chain: &ChainId) -> Vec<ChainHead> {
        self.engine
            .tips(chain)
            .iter()
            .filter_map(|id| Some(self.engine.kept(id)?.head()))
            .collect()
    }

    /// Adds to `page` what the asker lacks of `chain`, in number order: the
    /// content of what it asks for among the entries it has, and then the
    /// entries it does not have. `Err` is the number the page was full at.
    fn give_chain(
        &self,
        root: &Root,
        asker: &Asker<'_>,
        chain: ChainId,
        known: &Known,
        parts: &[Served],
        page: &mut Page,
    ) -> Result<Result<(), Sequence>, JournalError> {
        let fronts: Vec<_> = parts
            .iter()
            .map(|part| part.front(&chain, known.upto))
            .collect();
        let mut lines: Vec<_> = parts
            .iter()
            .zip(&fronts)
            .filter(|(_, front)| **front < known.upto)
            .map(|(part, front)| self.part_line(root, part, chain, *front))
            .collect();
        loop {
            let next = lines
                .iter_mut()
                .filter_map(|line| line.peek().copied())
                .min()
                .filter(|(number, _)| Some(*number) <= known.upto);
            let Some((number, id)) = next else {
                break;
            };
            for line in &mut lines {
                while line.next_if_eq(&(number, id)).is_some() {}
            }
            let Some(kept) = self.engine.kept(&id) else {
                continue;
            };
            // NOTE(ts): the asker has it when it is of a part it knows
            // further than this.
            let has = parts
                .iter()
                .zip(&fronts)
                .any(|(part, front)| part.same && Some(number) <= *front && part.has(kept));
            if has || !kept.is_full() || !self.passes_on(kept, asker.own) {
                continue;
            }
            if let Some(bytes) = self.delivery(&id, asker, parts)?
                && !page.push(id, bytes)
            {
                return Ok(Err(number));
            }
        }
        for (number, id) in self.engine.line(&chain, known.upto) {
            if known.past.contains(&id) {
                continue;
            }
            if let Some(bytes) = self.delivery(&id, asker, parts)?
                && !page.push(id, bytes)
            {
                return Ok(Err(number));
            }
        }
        Ok(Ok(()))
    }

    fn give_named(
        &self,
        root: &Root,
        asker: &Asker<'_>,
        parts: &[&(Part, Option<Digest>)],
        lacks: &[EntryId],
        rests: &[EntryId],
        space: usize,
    ) -> Result<Reply, JournalError> {
        let served: Vec<_> = parts
            .iter()
            .map(|(part, _)| self.served(root, part))
            .collect();
        let of: Vec<_> = parts
            .iter()
            .zip(&served)
            .filter(|((_, digest), served)| {
                served
                    .members
                    .as_ref()
                    .is_none_or(|members| *digest == Some(members.digest))
            })
            .map(|((part, _), _)| part.clone())
            .collect();
        let mut page = Page::new(space);
        let mut outside = Vec::new();
        let mut done = 0_u64;
        let kept = |id: &EntryId| {
            self.engine
                .kept(id)
                .filter(|kept| kept.root == *root && self.engine.is_in_chain(id))
        };
        let mut full = false;
        for id in lacks {
            if let Some(kept) = kept(id) {
                let wanted =
                    served.iter().any(|part| part.has(kept)) || self.is_about(kept, asker.key);
                if wanted && self.passes_on(kept, asker.own) {
                    if let Some(bytes) = self.delivery(id, asker, &served)?
                        && !page.push(*id, bytes)
                    {
                        full = true;
                        break;
                    }
                } else if !wanted && self.is_known_outside(root, kept, &of) {
                    outside.push(*id);
                }
            }
            done = done.saturating_add(1);
        }
        for id in rests {
            if full {
                break;
            }
            if let Some(kept) = kept(id).filter(|kept| served.iter().any(|part| part.has(kept))) {
                // NOTE(ts): all or none, so an asker with little room gets
                // the whole basis of one entry with each reply.
                let mut basis = Vec::new();
                for id in self.basis(kept) {
                    if let Some(record) = self.journal.entry(&id)?
                        && matches!(record.delivery(), Delivery::Full(_))
                    {
                        basis.push((id, record.durable().stored_bytes()));
                    }
                }
                full = !page.push_all(basis);
            }
            if full {
                break;
            }
            done = done.saturating_add(1);
        }
        Ok(Reply::Named {
            entries: page.entries,
            of,
            outside,
            done,
        })
    }

    /// Whether this node can say that `kept`, which is of none of `parts` as
    /// far as it reads, is of none of them.
    fn is_known_outside(&self, root: &Root, kept: &Kept, parts: &[Part]) -> bool {
        if !kept.is_hidden() {
            return true;
        }
        !kept.is_full()
            && parts.iter().all(|part| {
                self.walks.parts(root).any(|(held_part, held)| {
                    part.is_within(held_part)
                        && self.walks.is_wanted(root, held_part)
                        && self.explains(&held.extent, &kept.chain, kept.number, &kept.id)
                })
            })
    }

    /// What the change `kept` rests on: the statement it names, and what
    /// that in turn needs.
    fn basis(&self, kept: &Kept) -> Vec<EntryId> {
        let founding = |principal| self.engine.foundings(&Root::Principal(principal));
        let Some(change) = change_of(kept) else {
            return Vec::new();
        };
        let mut basis = founding(change.made_for);
        if let ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } = &change.by {
            if let Some(Statement::Lending(lending)) = self.engine.statement(id) {
                basis.extend(founding(lending.lender));
            }
            if self
                .engine
                .kept(id)
                .is_some_and(|stated| stated.root == kept.root && stated.statement().is_some())
            {
                basis.push(*id);
            }
        }
        basis
    }
}
