//! What a source answers to an ask.
//!
//! It works out everything from the ask and from what it holds, and keeps
//! nothing about the asker. What it gives is judged by the statements that
//! stand here now.

use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    ActsBy, Ask, ChainHead, ChainId, Content, Counts, Delivery, EntityRef, EntryId, Holder, NodeId,
    Part, Placing, PrincipalId, PublicKey, Reply, Root, Scope, Sequence, Signer, Statement,
    Subject,
};
use myko_journal::{Journal, JournalError};

use super::{
    Places, change_of,
    facts::{Facts, Label},
    is_of, may_read, merged,
    run::{Onward, Tips},
};
use crate::{
    node::Node,
    standing::{Body, Kept},
};

/// Whom a source answers.
struct Asker<'a> {
    key: &'a PublicKey,
    /// Whether it may read everything under the root.
    reads_all: bool,
    /// What the source itself may read now. It passes on nothing else of
    /// what it holds but what it wrote, so a node whose grant was withdrawn
    /// stops serving what it still has.
    own: &'a [Part],
}

/// What an asker and the source may read of a root now.
struct Rights {
    theirs: Vec<Part>,
    own: Vec<Part>,
}

impl Rights {
    fn asker<'a>(&'a self, key: &'a PublicKey) -> Asker<'a> {
        Asker {
            key,
            reads_all: self.theirs.contains(&Part::All),
            own: &self.own,
        }
    }
}

/// A part an asker asks for, as the source sees it.
struct Served<'a> {
    /// Its place in the ask.
    place: u64,
    part: &'a Part,
    /// What the source finds in the start of a [`Part::Under`] now. The asker
    /// may well want it, and works out for itself what more it wants.
    members: Option<Arc<BTreeSet<EntityRef>>>,
}

impl Served<'_> {
    fn has(&self, kept: &Kept) -> bool {
        static NONE: BTreeSet<EntityRef> = BTreeSet::new();
        is_of(kept, self.part, self.members.as_deref().unwrap_or(&NONE))
    }
}

/// What a source says of one entry it was asked about.
enum Said {
    /// Its content.
    Whole(EntryId, Vec<u8>),
    /// The parts it is outside of, by their place in the ask, and which
    /// entity it changes, when the source knows and was asked that.
    Of(Vec<u64>, Option<Label<Placing>>),
}

/// Runs of counts that say one thing each.
struct Tallied<K>(BTreeMap<K, Counts>);

/// Which chains an asker is told of: those with a statement or a receipt,
/// those with something of a part it asks for or that may have, and those it
/// named an entry of, which it holds already.
///
/// It is asked of one chain after the other until the page is full, so a
/// reply costs what it is about and not what there is.
struct Relevant<'a, J, S> {
    node: &'a Node<J, S>,
    root: &'a Root,
    all: bool,
    stating: Option<&'a BTreeSet<ChainId>>,
    /// The entries of the parts.
    places: Vec<&'a Places>,
    /// What this node cannot say of the parts.
    facts: Vec<(&'a Part, Facts<'a>)>,
    /// The chains with a header that is known to be of an entity of the parts.
    /// It is worked out when a chain is there that nothing else speaks for.
    lacking: OnceCell<BTreeSet<ChainId>>,
}

impl<'a, J: Journal, S: Signer> Relevant<'a, J, S> {
    fn new(node: &'a Node<J, S>, root: &'a Root, parts: &'a [Served<'a>]) -> Self {
        let mut of = BTreeSet::from([Part::Evidence]);
        for served in parts {
            match served.part {
                // NOTE(ts): who may ask for what an entity contains may read
                // every entity, so it is told of every chain with one.
                Part::Under(_) => drop(of.insert(Part::Of(Scope::Root))),
                Part::These(these) => {
                    of.extend(these.iter().map(|entity| {
                        Part::subject(&entity.ty, &Subject::Entity(entity.id.clone()))
                    }));
                }
                part => drop(of.insert(part.clone())),
            }
        }
        Self {
            node,
            root,
            all: parts.iter().any(|served| *served.part == Part::All),
            stating: node.walks.stating.get(root),
            places: of
                .iter()
                .filter_map(|part| node.walks.places(root, part))
                .collect(),
            facts: parts
                .iter()
                .map(|served| (served.part, node.facts(root, served.part)))
                .collect(),
            lacking: OnceCell::new(),
        }
    }

    /// `listed` is what the asker named of the chain.
    fn has(&self, chain: &ChainId, listed: Option<&BTreeSet<EntryId>>) -> bool {
        self.all
            || self.stating.is_some_and(|chains| chains.contains(chain))
            || self.places.iter().any(|places| {
                let from = (*chain, Sequence::FIRST, EntryId::LEAST);
                let first = places.range(from..).next();
                first.is_some_and(|(of, _, _)| of == chain)
            })
            || self.is_named_past_a_fork(chain)
            || listed
                .into_iter()
                .flatten()
                .any(|id| self.node.holds(chain, id))
            || self.hides(chain)
    }

    /// Whether a receipt may name an entry past a fork. A number says nothing
    /// of those, so the asker gets the headers of such a chain.
    fn is_named_past_a_fork(&self, chain: &ChainId) -> bool {
        self.node.engine.fork_point(chain).is_some()
            && self.node.engine.reported_of(self.root, chain).is_some()
    }

    /// Whether this node holds headers there that it cannot explain, or
    /// entries that it cannot read. The asker is told of them, so that it
    /// knows it lacks something.
    fn hides(&self, chain: &ChainId) -> bool {
        let engine = &self.node.engine;
        engine
            .unjudged(chain)
            .filter_map(|id| engine.kept(id))
            .any(|kept| kept.is_full() && kept.is_hidden())
            || self.facts.iter().any(|(part, facts)| match part {
                // What is about this node says nothing of the asker.
                Part::Mine => false,
                Part::Under(_) => engine.withheld(chain, None).next().is_some(),
                _ => {
                    self.node
                        .unexplained(&facts.spots(), chain)
                        .next()
                        .is_some()
                        || self.lacking().contains(chain)
                }
            })
    }
}

impl<J: Journal, S: Signer> Relevant<'_, J, S> {
    fn lacking(&self) -> &BTreeSet<ChainId> {
        self.lacking.get_or_init(|| {
            self.facts
                .iter()
                .filter(|(part, _)| !matches!(part, Part::Mine | Part::Under(_)))
                .flat_map(|(_, facts)| self.node.lacking_of(facts))
                .map(|(_, (chain, ..))| chain)
                .collect()
        })
    }
}

impl<K: Ord> Tallied<K> {
    /// Notes `key` of the entry counted `at`. Answers how many more runs that
    /// takes.
    fn costs(&self, key: &K, at: u64) -> usize {
        let last = self.0.get(key).and_then(|runs| runs.last());
        usize::from(last.is_none_or(|(_, end)| end.checked_add(1) != Some(at)))
    }

    fn add(&mut self, key: K, at: u64) {
        let runs = self.0.entry(key).or_default();
        match runs.last_mut() {
            Some((_, end)) if end.checked_add(1) == Some(at) => *end = at,
            _ => runs.push((at, at)),
        }
    }
}

/// The bytes one run of counts takes in a reply.
const RUN_BYTES: usize = 16;
/// About the bytes one label or one head takes in a reply.
const NAME_BYTES: usize = 200;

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
    /// The same in the order of the reply.
    order: Vec<EntryId>,
    space: usize,
}

impl Page {
    const fn new(space: usize) -> Self {
        Self {
            entries: Vec::new(),
            listed: BTreeSet::new(),
            order: Vec::new(),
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

    fn add(&mut self, id: EntryId, bytes: Vec<u8>) {
        self.space = self.space.saturating_sub(bytes.len());
        self.listed.insert(id);
        self.order.push(id);
        self.entries.push(bytes);
    }

    const fn has_room(&self) -> bool {
        self.entries.is_empty() || self.space > 0
    }

    const fn spend(&mut self, bytes: usize) {
        self.space = self.space.saturating_sub(bytes);
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// What the node with `key` may read under `root`, by the statements that
    /// stand at this node now. Empty when it may read nothing.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn readable(&self, root: &Root, key: &PublicKey) -> Result<Vec<Part>, JournalError> {
        self.running()?;
        Ok(self.may_be_read(root, key))
    }

    fn may_be_read(&self, root: &Root, key: &PublicKey) -> Vec<Part> {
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
        Ok(self.serve_on(asker, ask, space)?.0)
    }

    /// As [`Node::serve`], with what the asker has for this node to answer once
    /// it took the reply. [`Node::serve_next`] answers it, at once if need be.
    /// `None` when this node cannot tell.
    ///
    /// # Errors
    ///
    /// As [`Node::serve`].
    pub fn serve_on(
        &mut self,
        asker: &PublicKey,
        ask: &[u8],
        space: usize,
    ) -> Result<(Vec<u8>, Option<Onward>), JournalError> {
        self.expire()?;
        // NOTE(ts): an ask can name a great many things. One from a node that
        // may read nothing costs its bytes and this look, and is not read.
        let rights = match Ask::root_of(ask) {
            Ok(root) => self.rights(&root, asker)?,
            Err(_) => None,
        };
        let nothing = || (Reply::Nothing.encode(), None);
        let Some(rights) = rights else {
            return Ok(nothing());
        };
        let Ok(read) = Ask::decode(ask) else {
            return Ok(nothing());
        };
        if matches!(read, Ask::Named { .. }) {
            let reply = self.reply_named(&rights, asker, &read, space)?;
            return Ok((reply.encode(), None));
        }
        Onward::of(read, ask).map_or_else(
            || Ok(nothing()),
            |on| self.give_page(&rights.asker(asker), &rights.theirs, on, space),
        )
    }

    /// Answers what follows on the reply that gave `on`.
    ///
    /// # Errors
    ///
    /// As [`Node::serve`].
    pub fn serve_next(
        &mut self,
        asker: &PublicKey,
        on: Onward,
        space: usize,
    ) -> Result<(Vec<u8>, Option<Onward>), JournalError> {
        self.expire()?;
        let Some(rights) = self.rights(&on.root, asker)? else {
            return Ok((Reply::Nothing.encode(), None));
        };
        self.give_page(&rights.asker(asker), &rights.theirs, on, space)
    }

    /// Answers `on` to an asker that may read `theirs`.
    fn give_page(
        &self,
        asker: &Asker<'_>,
        theirs: &[Part],
        on: Onward,
        space: usize,
    ) -> Result<(Vec<u8>, Option<Onward>), JournalError> {
        let mut page = Page::new(space);
        let parts = self.served(&on.root, &on.parts, theirs);
        let (reply, passed) = self.give(asker, &on, &parts, &mut page)?;
        let has_more = matches!(reply, Reply::Entries { more: true, .. });
        let reply = reply.encode();
        let next = has_more.then(|| self.onward(on, &page.order, passed, reply.len()));
        Ok((reply, next.flatten()))
    }

    /// What decides what `asker` gets. `None` when that is nothing.
    fn rights(&self, root: &Root, asker: &PublicKey) -> Result<Option<Rights>, JournalError> {
        if !self.serves(root)? {
            return Ok(None);
        }
        let rights = Rights {
            theirs: self.may_be_read(root, asker),
            own: self.may_be_read(root, &self.key()),
        };
        Ok(Some(rights).filter(|rights| !rights.theirs.is_empty()))
    }

    /// Those of `parts` that who may read `theirs` is answered about.
    fn served<'a>(&self, root: &Root, parts: &'a [Part], theirs: &[Part]) -> Vec<Served<'a>> {
        let mut seen = BTreeSet::new();
        (0_u64..)
            .zip(parts)
            .filter(|(_, part)| may_read(theirs, part) && seen.insert(*part))
            .map(|(place, part)| Served {
                place,
                part,
                members: match part {
                    Part::Under(start) => Some(self.tree.under(*root, start)),
                    _ => None,
                },
            })
            .collect()
    }

    fn reply_named(
        &self,
        rights: &Rights,
        asker: &PublicKey,
        ask: &Ask,
        space: usize,
    ) -> Result<Reply, JournalError> {
        let Ask::Named {
            root,
            parts,
            places,
            runs,
            lacks,
            rests,
        } = ask
        else {
            return Ok(Reply::Nothing);
        };
        // NOTE(ts): which entity an entry changes is told only to who
        // may read every entity.
        let every = Part::Of(Scope::Root);
        let places = *places && may_read(&rights.theirs, &every) && may_read(&rights.own, &every);
        let parts = self.served(root, parts, &rights.theirs);
        let mut answer = Answering {
            node: self,
            to: &rights.asker(asker),
            root: *root,
            is_believed: self.engine.lists(root, &self.key()),
            facts: parts.iter().map(|one| self.facts(root, one.part)).collect(),
            parts: &parts,
            places,
            page: Page::new(space),
            by: Vec::new(),
            outside: Tallied(BTreeMap::new()),
            labels: Tallied(BTreeMap::new()),
            done: 0,
        };
        answer.all(runs, lacks, rests)?;
        Ok(answer.reply())
    }

    /// Whether `kept` is a statement that names the asker. The asker is
    /// given it whatever it asks for, since it says what the asker may do.
    ///
    /// Any key can sign a grant that names a principal. So who that is this node
    /// looks up only for a grant that counts. Else the answer would tell that it
    /// holds the founding by another root.
    fn is_about(&self, kept: &Kept, asker: &PublicKey) -> bool {
        let node = NodeId::of_first_key(asker);
        match kept.statement() {
            Some(Statement::Grant(grant)) => match &grant.holder {
                Holder::Node(holder) => *holder == node,
                Holder::Principal(principal) => {
                    let counts = self.engine.is_permitted(&kept.id);
                    let founding = self.engine.principal(principal).filter(|_| counts);
                    founding.is_some_and(|founding| {
                        let mut members = founding.nodes.members().iter();
                        members.any(|member| member.key == *asker)
                    })
                }
            },
            Some(Statement::ActsFor(acts)) => acts.node == node,
            // An offer is for the borrower to accept, on any of its nodes.
            Some(Statement::Lending(lending)) => {
                lending.node == node || self.engine.lists(&kept.root, asker)
            }
            _ => false,
        }
    }

    /// Whether this node passes on the content of `kept`.
    fn passes_on(&self, kept: &Kept, own: &[Part]) -> bool {
        change_of(kept).is_none()
            || kept.key == self.key()
            || own.iter().any(|right| is_of(kept, right, &BTreeSet::new()))
    }

    /// Whether the asker is given the content of `kept`: it is of a part it
    /// asked for, or says what the asker may do. One that this build cannot
    /// read may be either, and goes to who may read everything.
    fn is_for(&self, kept: &Kept, asker: &Asker<'_>, parts: &[Served<'_>]) -> bool {
        self.passes_on(kept, asker.own)
            && (parts.iter().any(|part| part.has(kept))
                || self.is_about(kept, asker.key)
                || asker.reads_all && is_unread(kept))
    }

    /// The bytes of `id` for the asker: whole when it is for it, and its
    /// header otherwise.
    fn delivery(
        &self,
        id: &EntryId,
        asker: &Asker<'_>,
        parts: &[Served<'_>],
    ) -> Result<Option<Vec<u8>>, JournalError> {
        let whole = self
            .engine
            .kept(id)
            .is_some_and(|kept| self.is_for(kept, asker, parts));
        Ok(self.journal.entry(id)?.map(|record| {
            let durable = record.durable().clone();
            if whole { durable } else { durable.withhold() }.stored_bytes()
        }))
    }

    /// What of `chain` an asker has that lists `tips` of it.
    fn known(&self, chain: &ChainId, tips: Option<&BTreeSet<EntryId>>) -> Known {
        let tips = tips.into_iter().flatten();
        let tips = tips.filter(|id| self.holds(chain, id));
        let tips = tips.filter_map(|id| self.engine.kept(id));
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

    /// Whether this node holds `id` in its place in `chain`. The answer to an
    /// ask rests on nothing it holds elsewhere. A chain is of one root, so that
    /// need not be looked at too.
    pub(super) fn holds(&self, chain: &ChainId, id: &EntryId) -> bool {
        self.engine.is_linked(id)
            && self
                .engine
                .kept(id)
                .is_some_and(|kept| kept.chain == *chain)
    }

    /// Whether this node speaks of `chain` under `root`.
    pub(super) fn is_served(&self, root: &Root, chain: &ChainId) -> bool {
        self.tells(root, chain) || Some(*chain) == self.own_chain(root)
    }

    /// The chains this node speaks of past `after`, by their id.
    fn served_after(&self, root: &Root, after: Option<ChainId>) -> impl Iterator<Item = ChainId> {
        let own = self.own_chain(root).filter(|own| Some(*own) > after);
        merged(self.told_after(root, after), own.into_iter())
    }

    /// Its own chain, when it has an entry. Nothing names a lender before its
    /// offer is accepted, and it gives the offer itself.
    fn own_chain(&self, root: &Root) -> Option<ChainId> {
        let own = ChainId::of(&self.key(), root);
        self.engine.last(&own).map(|_| own)
    }

    /// Fills `page`. Answers with the reply the last chain of which it speaks for
    /// good: the one before the chain of the last entry.
    fn give(
        &self,
        asker: &Asker<'_>,
        on: &Onward,
        parts: &[Served<'_>],
        page: &mut Page,
    ) -> Result<(Reply, Option<ChainId>), JournalError> {
        let root = &on.root;
        let listed: &Tips = &on.tips;
        let is_asked = |chain: &ChainId| on.until.is_none_or(|until| *chain <= until);
        let (mut before, mut passed) = (None, None);
        let mut heads = Vec::new();
        let mut more = false;
        if on.bare {
            // NOTE(ts): both, whatever the room. An asker that has the one
            // without the other can judge nothing, and asks the same again.
            for id in self.engine.foundings(root) {
                if let Some(record) = self.journal.entry(&id)? {
                    page.add(id, record.durable().stored_bytes());
                }
            }
        }
        let relevant = Relevant::new(self, root, parts);
        for chain in self
            .served_after(root, on.after)
            .take_while(|chain| is_asked(chain))
        {
            let ids = listed.get(&chain);
            if !relevant.has(&chain, ids) {
                before = Some(chain);
                continue;
            }
            if !page.has_room() {
                more = true;
                break;
            }
            let is_unknown = |ids: &BTreeSet<_>| !ids.iter().any(|id| self.holds(&chain, id));
            if ids.is_some_and(is_unknown) {
                let here = self.heads(&chain);
                page.spend(NAME_BYTES.saturating_mul(here.len()));
                heads.extend(here);
                before = Some(chain);
                continue;
            }
            let known = self.known(&chain, ids);
            let had = page.order.len();
            let is_all = self.give_chain(asker, chain, &known, parts, page)?;
            if page.order.len() > had {
                passed = before;
            }
            if !is_all {
                more = true;
                break;
            }
            before = Some(chain);
        }
        let walked = parts
            .iter()
            .filter(|served| {
                // What is about the asker can be anywhere.
                let part = match served.part {
                    Part::Mine => &Part::All,
                    part => part,
                };
                may_read(asker.own, part) && self.facts(root, part).walked
            })
            .map(|served| served.place)
            .collect();
        let reply = Reply::Entries {
            entries: std::mem::take(&mut page.entries),
            walked,
            heads,
            more,
        };
        Ok((reply, passed))
    }

    /// The last number of `chain` before a fork.
    fn last_unforked(&self, chain: &ChainId) -> Option<Sequence> {
        self.engine.fork_point(chain).map_or_else(
            || self.engine.last(chain).map(|head| head.number),
            Sequence::previous,
        )
    }

    fn kept_at(&self, chain: &ChainId, number: Sequence) -> Option<&Kept> {
        self.engine.kept(self.engine.at(chain, number).first()?)
    }

    fn heads(&self, chain: &ChainId) -> Vec<ChainHead> {
        self.engine
            .tips(chain)
            .iter()
            .filter_map(|id| Some(self.engine.kept(id)?.head()))
            .collect()
    }

    /// Adds to `page` the entries of `chain` that the asker does not have, in
    /// number order. Answers no when the page was full first.
    fn give_chain(
        &self,
        asker: &Asker<'_>,
        chain: ChainId,
        known: &Known,
        parts: &[Served<'_>],
        page: &mut Page,
    ) -> Result<bool, JournalError> {
        for (_, id) in self.engine.line(&chain, known.upto) {
            if known.past.contains(&id) {
                continue;
            }
            if let Some(bytes) = self.delivery(&id, asker, parts)?
                && !page.push(id, bytes)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether `kept` is a grant to a principal whose nodes this node does
    /// not know, so it may be about the asker. One that does not count is about
    /// nobody.
    fn may_be_about(&self, kept: &Kept) -> bool {
        self.engine.is_permitted(&kept.id)
            && matches!(kept.statement(), Some(Statement::Grant(grant))
            if matches!(&grant.holder, Holder::Principal(principal)
                if self.engine.principal(principal).is_none()))
    }

    /// What `kept` rests on: for a change the statement it names and what that
    /// in turn needs, and for a grant, a login or an offer the founding of whom
    /// it is for or from. For what was made through a session it is what
    /// proves the sign-in too.
    ///
    /// NOTE(ts): of statements only those under the same root. A sign-in lies
    /// under the owner. Who may read a write under a thing need not be one who
    /// may read there, and an ask is of one root.
    ///
    /// Any key can sign an entry that names a principal. This node may know that
    /// one by another root alone, so it gives a founding only for what counts
    /// under this one. An asker takes no other.
    fn basis(&self, kept: &Kept) -> Vec<EntryId> {
        // NOTE(ts): the statements first. An asker takes the founding of a
        // principal once it holds what names that principal.
        let mut stated = Vec::new();
        let mut people = Vec::new();
        self.rests_of(kept, &mut stated, &mut people);
        let mut seen = BTreeSet::new();
        let mut basis = Vec::new();
        for id in stated {
            let Some(on) = self
                .engine
                .kept(&id)
                .filter(|on| on.root == kept.root && on.statement().is_some() && seen.insert(id))
            else {
                continue;
            };
            if self.engine.is_permitted(&id) {
                match on.statement() {
                    Some(Statement::Lending(lending)) => people.push(lending.lender),
                    Some(Statement::Login(login)) => people.push(login.principal),
                    _ => {}
                }
            }
            basis.push(id);
        }
        let foundings = people
            .into_iter()
            .flat_map(|id| self.engine.foundings(&Root::Principal(id)))
            .filter(|id| seen.insert(*id));
        basis.extend(foundings);
        basis
    }

    /// Adds the statements that `kept` names or its sign-in rests on to
    /// `stated`, and the principals that it names and that count here to
    /// `people`.
    fn rests_of(&self, kept: &Kept, stated: &mut Vec<EntryId>, people: &mut Vec<PrincipalId>) {
        let mut proof = None;
        if let Some(change) = change_of(kept) {
            if self.engine.names_principal(&kept.root, &change.made_for) {
                people.push(change.made_for);
            }
            match &change.by {
                ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } => stated.push(*id),
                ActsBy::Session {
                    grant, proof: with, ..
                } => {
                    stated.extend(*grant);
                    proof = with.as_deref();
                }
                ActsBy::Designation(_) => {}
            }
        }
        let statement = kept.statement();
        match statement.filter(|_| self.engine.is_permitted(&kept.id)) {
            Some(Statement::Grant(grant)) => {
                if let Holder::Principal(principal) = grant.holder {
                    people.push(principal);
                }
            }
            Some(Statement::Lending(lending)) => people.push(lending.lender),
            Some(Statement::Login(login)) => people.push(login.principal),
            _ => {}
        }
        if let Body::Read(Content::Through(through)) = &kept.body {
            proof = through.proof.as_deref();
        }
        if let Some(proof) = proof {
            stated.extend([proof.page, proof.login, proof.keys]);
        }
        // NOTE(ts): of a sign-in that lies elsewhere nothing here is given, so
        // the answer must not tell that it is held.
        if let Some(id) = kept.used_session()
            && self.engine.kept(id).is_some_and(|it| it.root == kept.root)
            && let Some(Statement::Session(session)) = self.engine.statement(id)
        {
            stated.extend([session.terms.page, session.terms.login, session.keys, *id]);
        }
    }
}

/// The answer to an ask that names entries, as it is put together.
struct Answering<'a, J, S> {
    node: &'a Node<J, S>,
    to: &'a Asker<'a>,
    root: Root,
    /// Whether the asker believes this node about what a header hides.
    is_believed: bool,
    parts: &'a [Served<'a>],
    /// What this node knows for each of the parts.
    facts: Vec<Facts<'a>>,
    places: bool,
    page: Page,
    by: Vec<ChainHead>,
    outside: Tallied<u64>,
    labels: Tallied<Option<Placing>>,
    done: u64,
}

impl<'a, J: Journal, S: Signer> Answering<'a, J, S> {
    /// Looks at everything named, in order, until the page is full.
    fn all(
        &mut self,
        runs: &[(ChainId, Vec<(Sequence, Sequence)>)],
        lacks: &[EntryId],
        rests: &[EntryId],
    ) -> Result<(), JournalError> {
        for (chain, runs) in runs {
            // NOTE(ts): a number says something of one branch, so of a chain
            // that is forked here only what comes before.
            let last = if self.node.is_served(&self.root, chain) {
                self.node.last_unforked(chain).map_or(0, Sequence::get)
            } else {
                0
            };
            // NOTE(ts): below a fork a chain is one line. Whoever has the same
            // entry at the last number has the same ones before it.
            let end = runs.iter().map(|(_, to)| to.get().min(last)).max();
            // NOTE(ts): the one before the first number too. An asker that lacks
            // all of the run knows by it that the run goes on from what it has.
            let before = runs.iter().map(|(from, _)| from.get()).min();
            let before = before.and_then(|from| from.checked_sub(1));
            let ends: BTreeSet<_> = [before.filter(|before| *before <= last), end]
                .into_iter()
                .flatten()
                .collect();
            for number in ends.into_iter().filter_map(Sequence::new) {
                if let Some(kept) = self.node.kept_at(chain, number) {
                    self.page.spend(NAME_BYTES);
                    self.by.push(kept.head());
                }
            }
            for (from, to) in runs {
                let mut at = Some(*from);
                while let Some(number) = at.filter(|at| at <= to && at.get() <= last) {
                    let kept = self.node.kept_at(chain, number);
                    if !self.look(kept)? {
                        return Ok(());
                    }
                    at = number.next();
                }
                // What of the run is not held here takes no step.
                let looked = last.min(to.get()).max(from.get().saturating_sub(1));
                let left = to.get().saturating_sub(looked);
                self.done = self.done.saturating_add(left);
            }
        }
        for id in lacks {
            let kept = self.node.engine.kept(id).filter(|kept| {
                // A chain is of one root, so this leaves out every other.
                self.node.engine.is_linked(id) && self.node.is_served(&self.root, &kept.chain)
            });
            if !self.look(kept)? {
                return Ok(());
            }
        }
        for id in rests {
            if !self.rest(id)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Whether what takes `bytes` still fits. The first entry always does, so
    /// every reply gets the asker further.
    const fn fits(&self, bytes: usize) -> bool {
        self.done == 0 || bytes <= self.page.space
    }

    /// Says what it can of one entry. Answers no, and says nothing, when the
    /// page is full.
    fn look(&mut self, kept: Option<&'a Kept>) -> Result<bool, JournalError> {
        let said = match kept {
            Some(kept) => self.say(kept)?,
            None => Said::Of(Vec::new(), None),
        };
        match said {
            Said::Whole(id, bytes) => {
                if !self.fits(bytes.len()) {
                    return Ok(false);
                }
                self.page.add(id, bytes);
            }
            Said::Of(outside, label) => {
                let runs: usize = outside
                    .iter()
                    .map(|part| self.outside.costs(part, self.done))
                    .sum();
                let names = label.as_ref().map_or(0, |label| {
                    self.labels
                        .costs(&label.0, self.done)
                        .saturating_mul(NAME_BYTES)
                });
                // NOTE(ts): a byte for each entry that was looked at, so that
                // no ask has a source look at more than a reply is worth.
                let bytes = runs
                    .saturating_mul(RUN_BYTES)
                    .saturating_add(names)
                    .saturating_add(1);
                if !self.fits(bytes) {
                    return Ok(false);
                }
                self.page.spend(bytes);
                for part in outside {
                    self.outside.add(part, self.done);
                }
                if let Some(label) = label {
                    self.labels.add(label.0, self.done);
                }
            }
        }
        self.done = self.done.saturating_add(1);
        Ok(true)
    }

    fn say(&self, kept: &Kept) -> Result<Said, JournalError> {
        if kept.is_full() && self.node.is_for(kept, self.to, self.parts) {
            let record = self.node.journal.entry(&kept.id)?;
            return Ok(record.map_or(Said::Of(Vec::new(), None), |record| {
                Said::Whole(kept.id, record.durable().stored_bytes())
            }));
        }
        // NOTE(ts): it says nothing of an entry that it cannot read itself.
        if is_unread(kept) {
            return Ok(Said::Of(Vec::new(), None));
        }
        let fork = self.node.engine.fork_point(&kept.chain);
        let outside = self
            .parts
            .iter()
            .zip(&self.facts)
            .filter(|(part, _)| self.is_believed && !matches!(*part.part, Part::Under(_)))
            .filter(|(part, facts)| {
                if *part.part == Part::Mine {
                    // NOTE(ts): it is not for the asker, or it would have
                    // been given. Of a header nobody but the asker's own
                    // principal can tell, so that stays open.
                    kept.is_full() && !self.node.may_be_about(kept)
                } else if kept.is_full() {
                    !part.has(kept)
                } else {
                    facts.is_outside(kept, fork)
                }
            })
            .map(|(part, _)| part.place)
            .collect();
        let label = if !self.places {
            None
        } else if kept.is_full() {
            Some(Label(self.node.placing(kept)))
        } else {
            self.node
                .walks
                .labels
                .get(&self.root)
                .and_then(|labels| labels.label(kept, fork))
                .map(|label| Label(label.0.cloned()))
        };
        Ok(Said::Of(outside, label))
    }

    /// Gives what an entry rests on, all of it or none, so an asker with
    /// little room gets the whole basis of one entry with each reply.
    fn rest(&mut self, id: &EntryId) -> Result<bool, JournalError> {
        let kept = self.node.engine.kept(id).filter(|kept| {
            kept.root == self.root
                && self.node.engine.is_in_chain(id)
                && (self.parts.iter().any(|part| part.has(kept))
                    || self.node.is_about(kept, self.to.key))
        });
        let mut basis = Vec::new();
        for id in kept.map(|kept| self.node.basis(kept)).unwrap_or_default() {
            if !self.page.listed.contains(&id)
                && let Some(record) = self.node.journal.entry(&id)?
                && matches!(record.delivery(), Delivery::Full(_))
            {
                basis.push((id, record.durable().stored_bytes()));
            }
        }
        let bytes = basis
            .iter()
            .map(|(_, bytes)| bytes.len())
            .sum::<usize>()
            .saturating_add(1);
        if !self.fits(bytes) {
            return Ok(false);
        }
        self.page.spend(1);
        for (id, bytes) in basis {
            self.page.add(id, bytes);
        }
        self.done = self.done.saturating_add(1);
        Ok(true)
    }

    fn reply(self) -> Reply {
        Reply::Named {
            entries: self.page.entries,
            by: self.by,
            outside: self.outside.0.into_iter().collect(),
            labels: self.labels.0.into_iter().collect(),
            done: self.done,
        }
    }
}

/// Whether this build holds the content of `kept` and cannot say what it is.
const fn is_unread(kept: &Kept) -> bool {
    matches!(kept.body, Body::Unread(_) | Body::Malformed(_))
}
