//! What a source answers to an ask.
//!
//! It works out everything from the ask and from what it holds, and keeps
//! nothing about the asker. What it gives is judged by the statements that
//! stand here now.
//!
//! An answer is worked out in slices, see [`Serving`]. Between two of them the
//! node may change in any way. What was put into a reply stays right, since an
//! entry never changes and what is said of one is a fact about it. What came
//! since may be missing, as it is when it comes a moment after the reply. Only a
//! right that ended takes something back, and then the reply is begun anew.

mod entries;
mod named;
mod parts;

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Access, ActsBy, AskCursor, AskDigest, AskHead, AskItem, ChainHead, ChainId, Counts, EntryId,
    Grant, Holder, NodeId, Part, PublicKey, Reply, Root, Scope, Sequence, Signer, Statement,
    Subject, TypeName,
};
use myko_journal::{Journal, JournalError};

use self::{entries::Entries, named::Named, parts::Wanted};
use super::{
    change_of, is_of, merged,
    run::{Listing, Onward},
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
#[derive(Debug, Clone)]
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

    /// Whether nothing that `other` lets read may not be read any more.
    fn has_all_of(&self, other: &Self) -> bool {
        let is_in = |parts: &[Part], other: &[Part]| other.iter().all(|part| parts.contains(part));
        is_in(&self.theirs, &other.theirs) && is_in(&self.own, &other.own)
    }
}

/// How much may be done before anything else gets its turn. It is counted in
/// things that are looked at, of which hashing or copying [`COPIED`] bytes is one.
#[derive(Debug)]
struct Work {
    most: usize,
    left: usize,
}

/// The bytes that are hashed or copied in about the time in which one part or
/// one id is read.
const COPIED: usize = 1024;
/// How many bytes are hashed or copied in one go.
const PIECE: usize = 16 * COPIED;

impl Work {
    const fn new(most: usize) -> Self {
        Self { most, left: most }
    }

    const fn left(&self) -> usize {
        self.left
    }

    const fn is_over(&self) -> bool {
        self.left == 0
    }

    const fn spend(&mut self, things: usize) {
        self.left = self.left.saturating_sub(things);
    }

    const fn spend_bytes(&mut self, bytes: usize) {
        self.spend(bytes / COPIED);
    }

    /// How many things are looked at together, when each is held against one of
    /// some others.
    const fn share(&self) -> usize {
        let share = self.most / 4;
        if share == 0 { 1 } else { share }
    }
}

/// An ask that is being answered.
///
/// It holds the ask in the bytes that it came in, what the asker listed of what
/// this node holds, and one reply. To drop it is to answer nothing.
#[derive(Debug)]
pub struct Serving {
    space: usize,
    stage: Stage,
}

#[derive(Debug)]
enum Stage {
    Came(Vec<u8>),
    Reading(Box<Reading>),
    /// It goes on from a reply. What was listed of the chains that it is past
    /// is dropped first.
    Onward(Box<Onward>),
    Entries(Box<Entries>),
    Named(Box<Named>),
}

/// An ask that is gone through a first time. Nothing is answered to one that is
/// malformed at its end.
#[derive(Debug)]
struct Reading {
    body: Vec<u8>,
    head: AskHead,
    at: AskCursor,
    /// Where the parts begin, and what comes after them.
    parts: Option<AskCursor>,
    names: Option<AskCursor>,
    digest: AskDigest,
    hashed: usize,
    listed: Listing,
    is_over: bool,
    /// It was hashed to its end too.
    is_read: bool,
    /// The bytes that are kept of it.
    kept: Vec<u8>,
}

/// What a slice came to.
#[derive(Debug)]
pub enum Slice<T = Serving> {
    More(T),
    /// The reply, and what the asker has for this node to answer once it took
    /// that. `None` when this node cannot tell.
    Done(Vec<u8>, Option<Box<Onward>>),
}

impl Slice {
    fn nothing() -> Self {
        Self::Done(Reply::Nothing.encode(), None)
    }
}

impl Serving {
    /// An answer to `ask` in about `space` bytes of entries.
    #[must_use]
    pub const fn new(ask: Vec<u8>, space: usize) -> Self {
        Self {
            space,
            stage: Stage::Came(ask),
        }
    }

    /// An answer to what follows on the reply that gave `on`.
    #[must_use]
    pub const fn next(on: Box<Onward>, space: usize) -> Self {
        Self {
            space,
            stage: Stage::Onward(on),
        }
    }

    /// Whether nothing was done for it yet.
    #[must_use]
    pub const fn is_new(&self) -> bool {
        matches!(self.stage, Stage::Came(_) | Stage::Onward(_))
    }

    /// How many bytes of the ask it holds.
    #[must_use]
    pub fn held(&self) -> usize {
        match &self.stage {
            Stage::Came(ask) => ask.len(),
            Stage::Reading(reading) => reading.body.len(),
            Stage::Onward(on) => on.body.len(),
            Stage::Entries(reply) => reply.held(),
            Stage::Named(reply) => reply.held(),
        }
    }
}

/// Runs of counts that say one thing each.
#[derive(Debug)]
struct Tallied<K>(BTreeMap<K, Counts>);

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

impl Tallied<u64> {
    /// Drops what is counted from `from` on, of what comes after `after` and as
    /// far as there is work for. Answers whether that was all.
    fn cut(&mut self, after: &mut Option<u64>, from: u64, work: &mut Work) -> bool {
        let next = after.map_or(Some(0), |after| after.checked_add(1));
        let Some(next) = next else { return true };
        for (key, runs) in self.0.range_mut(next..) {
            if work.is_over() {
                return false;
            }
            work.spend(1);
            while runs.pop_if(|(start, _)| *start >= from).is_some() {}
            if let Some((_, end)) = runs.last_mut() {
                *end = (*end).min(from.saturating_sub(1));
            }
            *after = Some(*key);
        }
        self.0.retain(|_, runs| !runs.is_empty());
        true
    }
}

/// The bytes one run of counts takes in a reply.
const RUN_BYTES: usize = 16;
/// About the bytes one label or one head takes in a reply.
const NAME_BYTES: usize = 200;

/// The deliveries of one reply, up to the room there is for them.
#[derive(Debug)]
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

    /// Every grant under `root` that stands at this node now, each with the
    /// entry that states it. A removal names that entry.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn grants(&self, root: &Root) -> Result<Vec<(EntryId, Grant)>, JournalError> {
        self.running()?;
        let ids = self.engine.speaking_under(root).into_iter();
        Ok(ids
            .filter_map(|id| match self.engine.statement(&id)? {
                Statement::Grant(grant) => Some((id, grant.clone())),
                _ => None,
            })
            .collect())
    }

    /// What this node may write under `root` for the root's owner now by
    /// statements that name the node itself: the scope of each standing write
    /// grant, and [`Scope::Root`] for an acts-for statement. Empty when none
    /// does, as for a root that this node's own principal owns. A grant to a
    /// principal is written with [`Node::write_for`] and is not here.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn write_scopes(&self, root: &Root) -> Result<Vec<Scope>, JournalError> {
        let own = NodeId::of_first_key(&self.key());
        let grants = self.write_grants_of(root, &own)?;
        Ok(grants.into_iter().map(|(_, scope)| scope).collect())
    }

    /// The statements under `root` that let the node `holder` write for the
    /// root's owner now, each with what it covers: the scope of a write grant,
    /// and [`Scope::Root`] for an acts-for statement.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn write_grants_of(
        &self,
        root: &Root,
        holder: &NodeId,
    ) -> Result<Vec<(EntryId, Scope)>, JournalError> {
        self.running()?;
        let speaking = self.engine.speaking(root, holder);
        Ok(speaking
            .into_iter()
            .filter_map(|id| match self.engine.statement(&id)? {
                Statement::Grant(grant) if grant.access.allows(Access::Write) => {
                    Some((id, grant.scope.clone()))
                }
                Statement::ActsFor(_) => Some((id, Scope::Root)),
                _ => None,
            })
            .collect())
    }

    /// The statement that lets this node write `subject` of type `ty` under
    /// `root` for the root's owner now, for [`Node::write_under`]. `None`
    /// when none does, as for a root that this node's own principal owns.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn writes_with(
        &self,
        root: &Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Result<Option<EntryId>, JournalError> {
        self.running()?;
        let own = self
            .engine
            .speaking(root, &NodeId::of_first_key(&self.key()));
        Ok(own.into_iter().find(|id| match self.engine.statement(id) {
            Some(Statement::Grant(grant)) => {
                grant.access.allows(Access::Write) && grant.scope.covers(ty, subject)
            }
            Some(Statement::ActsFor(_)) => true,
            _ => false,
        }))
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
        self.serve_all(asker, Serving::new(ask.to_vec(), space))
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
        self.serve_all(asker, Serving::next(Box::new(on), space))
    }

    fn serve_all(
        &mut self,
        asker: &PublicKey,
        mut serving: Serving,
    ) -> Result<(Vec<u8>, Option<Onward>), JournalError> {
        loop {
            match self.serve_some(asker, serving, usize::MAX)? {
                Slice::More(more) => serving = more,
                Slice::Done(reply, next) => return Ok((reply, next.map(|on| *on))),
            }
        }
    }

    /// Goes on with an answer to `asker`, until about `work` things were looked
    /// at. Anything may be done with the node before it goes on again.
    ///
    /// The last slice puts the bytes of the reply together in one go, however
    /// long that is. Only a reply that speaks of each of very many parts is long.
    ///
    /// # Errors
    ///
    /// As [`Node::serve`].
    pub fn serve_some(
        &mut self,
        asker: &PublicKey,
        serving: Serving,
        work: usize,
    ) -> Result<Slice, JournalError> {
        self.expire()?;
        let Serving { space, stage } = serving;
        // NOTE(ts): an ask can name a great many things. One from a node that
        // may read nothing costs its bytes and this look, and is not read.
        let root = match &stage {
            Stage::Came(ask) => myko_entry::Ask::root_of(ask).ok(),
            Stage::Reading(reading) => Some(*reading.root()),
            Stage::Onward(on) => Some(on.root),
            Stage::Entries(reply) => Some(*reply.root()),
            Stage::Named(reply) => Some(*reply.root()),
        };
        let rights = match &root {
            Some(root) => self.rights(root, asker)?,
            None => None,
        };
        let Some(rights) = rights else {
            return Ok(Slice::nothing());
        };
        let work = &mut Work::new(work);
        let slice = match stage {
            Stage::Came(ask) => match Reading::of(ask) {
                Some(reading) => self.read_on(asker, reading, rights, space, work)?,
                None => return Ok(Slice::nothing()),
            },
            Stage::Reading(reading) => self.read_on(asker, *reading, rights, space, work)?,
            Stage::Onward(on) => self.go_onward(asker, *on, rights, space, work)?,
            Stage::Entries(reply) => {
                let slice = self.go_on_entries(asker, *reply, Some(rights), work)?;
                staged(slice, Stage::Entries)
            }
            Stage::Named(reply) => {
                let slice = self.go_on_named(asker, *reply, Some(rights), work)?;
                staged(slice, Stage::Named)
            }
        };
        Ok(match slice {
            Slice::More(stage) => Slice::More(Serving { space, stage }),
            Slice::Done(reply, next) => Slice::Done(reply, next),
        })
    }

    /// Goes on through an ask, and begins to answer it at its end.
    fn read_on(
        &self,
        asker: &PublicKey,
        mut reading: Reading,
        rights: Rights,
        space: usize,
        work: &mut Work,
    ) -> Result<Slice<Stage>, JournalError> {
        if !reading.is_read && !self.read_through(&mut reading, work) {
            return Ok(Slice::Done(Reply::Nothing.encode(), None));
        }
        if !reading.is_read || !reading.keep(work) {
            return Ok(Slice::More(Stage::Reading(Box::new(reading))));
        }
        let Reading {
            body,
            head,
            parts: Some(parts),
            names,
            digest,
            listed,
            ..
        } = reading
        else {
            return Ok(Slice::Done(Reply::Nothing.encode(), None));
        };
        match (head, names) {
            (
                AskHead::Entries {
                    root,
                    bare,
                    after,
                    until,
                },
                _,
            ) => {
                let on = Onward {
                    root,
                    bare,
                    after,
                    until,
                    tips: listed.tips,
                    parts_size: body.len().saturating_sub(parts.offset()),
                    body,
                    parts,
                    digest: digest.finish(),
                };
                self.go_onward(asker, on, rights, space, work)
            }
            (AskHead::Named { root }, Some(names)) => {
                let reply = self.begin_named(root, body, (parts, names), rights, space);
                let slice = self.go_on_named(asker, reply, None, work)?;
                Ok(staged(slice, Stage::Named))
            }
            (AskHead::Named { .. }, None) => Ok(Slice::Done(Reply::Nothing.encode(), None)),
        }
    }

    /// Reads on in an ask. Answers no when it is malformed.
    fn read_through(&self, reading: &mut Reading, work: &mut Work) -> bool {
        let own = self.own_chain(reading.root());
        while !work.is_over() {
            if reading.hash(work) {
                continue;
            }
            if reading.is_over {
                reading.is_read = true;
                return true;
            }
            work.spend(1);
            reading.note_place();
            let Ok(item) = reading.at.next(&reading.body) else {
                return false;
            };
            match (item, reading.head) {
                (
                    Some(AskItem::Tip(chain, id)),
                    AskHead::Entries {
                        root, after, until, ..
                    },
                ) if Some(chain) > after && until.is_none_or(|last| chain <= last) => {
                    self.note_listed((&root, own), &mut reading.listed, chain, id);
                }
                (Some(_), _) => {}
                (None, _) => reading.is_over = true,
            }
        }
        true
    }

    /// Goes on from a reply, or begins with an ask.
    fn go_onward(
        &self,
        asker: &PublicKey,
        mut on: Onward,
        rights: Rights,
        space: usize,
        work: &mut Work,
    ) -> Result<Slice<Stage>, JournalError> {
        while let Some(first) = on.tips.first_entry()
            && Some(*first.key()) <= on.after
        {
            if work.is_over() {
                return Ok(Slice::More(Stage::Onward(Box::new(on))));
            }
            work.spend(1);
            first.remove();
        }
        let reply = self.begin_entries(on, rights, space)?;
        Ok(staged(
            self.go_on_entries(asker, reply, None, work)?,
            Stage::Entries,
        ))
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

    /// Whether the asker is given the content of `kept`: `is_asked`, since it is
    /// of a part it asked for, or it says what the asker may do. One that this
    /// build cannot read may be either, and goes to who may read everything.
    fn is_for(&self, kept: &Kept, asker: &Asker<'_>, is_asked: bool) -> bool {
        self.passes_on(kept, asker.own)
            && (is_asked || self.is_about(kept, asker.key) || asker.reads_all && is_unread(kept))
    }

    /// The bytes of an entry for the asker: whole when it is for it, and its
    /// header otherwise.
    fn delivery(
        &self,
        wanted: &Wanted,
        asker: &Asker<'_>,
    ) -> Result<Option<Vec<u8>>, JournalError> {
        let whole = self
            .engine
            .kept(&wanted.id)
            .is_some_and(|kept| self.is_for(kept, asker, wanted.is_asked));
        Ok(self.journal.entry(&wanted.id)?.map(|record| {
            let durable = record.durable().clone();
            if whole { durable } else { durable.withhold() }.stored_bytes()
        }))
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
    /// in turn needs, and for a grant or an offer the founding of whom it is for
    /// or from.
    ///
    /// Any key can sign an entry that names a principal. This node may know that
    /// one by another root alone, so it gives a founding only for what counts
    /// under this one. An asker takes no other.
    fn basis(&self, kept: &Kept) -> Vec<EntryId> {
        let founding = |principal| self.engine.foundings(&Root::Principal(principal));
        let Some(change) = change_of(kept) else {
            if !self.engine.is_permitted(&kept.id) {
                return Vec::new();
            }
            return match kept.statement() {
                Some(Statement::Grant(grant)) => match grant.holder {
                    Holder::Principal(principal) => founding(principal),
                    Holder::Node(_) => Vec::new(),
                },
                Some(Statement::Lending(lending)) => founding(lending.lender),
                _ => Vec::new(),
            };
        };
        // NOTE(ts): the statement first. An asker takes the founding of a
        // principal once it holds what names that principal.
        let mut basis = Vec::new();
        let mut foundings = Vec::new();
        if self.engine.names_principal(&kept.root, &change.made_for) {
            foundings.extend(founding(change.made_for));
        }
        if let ActsBy::Statement(id) | ActsBy::Grant { grant: id, .. } = &change.by
            && let Some(stated) = self.engine.kept(id)
            && stated.root == kept.root
            && let Some(statement) = stated.statement()
        {
            if let Statement::Lending(lending) = statement
                && self.engine.is_permitted(id)
            {
                foundings.extend(founding(lending.lender));
            }
            basis.push(*id);
        }
        basis.extend(foundings);
        basis
    }
}

impl Reading {
    fn of(body: Vec<u8>) -> Option<Self> {
        let (head, at) = AskCursor::begin(&body).ok()?;
        Some(Self {
            body,
            head,
            at,
            parts: None,
            names: None,
            digest: AskDigest::default(),
            hashed: 0,
            listed: Listing::default(),
            is_over: false,
            is_read: false,
            kept: Vec::new(),
        })
    }

    const fn root(&self) -> &Root {
        match &self.head {
            AskHead::Entries { root, .. } | AskHead::Named { root } => root,
        }
    }

    /// Hashes a piece of what was read, once there is one. Answers whether it
    /// did.
    fn hash(&mut self, work: &mut Work) -> bool {
        if matches!(self.head, AskHead::Named { .. }) {
            return false;
        }
        let read = self.body.get(self.hashed..self.at.offset());
        let read = read.unwrap_or_default();
        if read.is_empty() || read.len() < PIECE && !self.is_over {
            return false;
        }
        let piece = read.get(..PIECE).unwrap_or(read);
        self.digest.update(piece);
        work.spend_bytes(piece.len());
        self.hashed = self.hashed.saturating_add(piece.len());
        true
    }

    /// Notes where the parts begin, and what comes after them.
    fn note_place(&mut self) {
        let is_in_parts = self.at.is_in_parts();
        let is_named = matches!(self.head, AskHead::Named { .. });
        if self.parts.is_none() && (is_in_parts || is_named || self.at.is_at_end()) {
            self.parts = Some(self.at.clone());
        }
        if self.names.is_none() && is_named && !is_in_parts {
            self.names = Some(self.at.clone());
        }
    }

    /// Drops what comes before the parts, once it says nothing more. What is
    /// left is moved only when that is the smaller half. Answers whether that is
    /// done.
    fn keep(&mut self, work: &mut Work) -> bool {
        let from = self.parts.as_ref().map_or(0, AskCursor::offset);
        if self.names.is_some() || from <= self.body.len() / 2 {
            return true;
        }
        let whole = self.body.len().saturating_sub(from);
        self.kept
            .reserve_exact(whole.saturating_sub(self.kept.len()));
        loop {
            let at = from.saturating_add(self.kept.len());
            let left = self.body.get(at..).unwrap_or_default();
            if left.is_empty() {
                self.body = std::mem::take(&mut self.kept);
                self.parts = self.parts.take().map(|parts| parts.moved(from));
                return true;
            }
            if work.is_over() {
                return false;
            }
            let piece = left.get(..PIECE).unwrap_or(left);
            work.spend_bytes(piece.len());
            self.kept.extend_from_slice(piece);
        }
    }
}

fn staged<T>(slice: Slice<T>, stage: impl FnOnce(Box<T>) -> Stage) -> Slice<Stage> {
    match slice {
        Slice::More(reply) => Slice::More(stage(Box::new(reply))),
        Slice::Done(reply, next) => Slice::Done(reply, next),
    }
}

/// Whether this build holds the content of `kept` and cannot say what it is.
const fn is_unread(kept: &Kept) -> bool {
    matches!(kept.body, Body::Unread(_) | Body::Malformed(_))
}
