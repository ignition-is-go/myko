//! Walks: what a node copies, how it finds what it lacks, and how it knows
//! that its copy is complete.
//!
//! A node wants parts of a root. For each part it keeps how far it knows it:
//! for each chain, the number up to which a source that held the part whole
//! gave everything of it, and the ids past that number that a source said
//! are outside. A header that neither explains may hide a change of the
//! part, so it is a gap. An answer with no gap is complete, as of the last
//! source that was walked to its end.
//!
//! Only a node on the owner's list is believed about what a header hides.
//! Every other source gives entries, which carry their own proof, and
//! nothing it claims is noted.
//!
//! A source keeps nothing about its askers. An asker works out what to ask
//! from what it holds, so a walk that stops anywhere goes on from there.

mod asker;
mod source;

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ChainHead, ChainId, Change, Content, EntityRef, EntryId, Extent, Malformed, Part, PublicKey,
    Root, Scope, Sequence, Signer, Statement, Subject, TypeName, decode_refs, encode_refs,
};
use myko_journal::{Journal, JournalError, Note, Noted};

use super::Node;
use crate::{
    standing::{Body, Kept, engine::Engine},
    verdict::{Awaiting, Verdict},
};

/// The bytes of one id on the wire, with its length.
const ID_BYTES: usize = 85;

/// Something a node knows it lacks, so an answer over a part of a root may
/// not be the whole one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    /// No source that held the part whole was ever walked to its end, and
    /// this node did not found the root.
    NeverWalked,
    /// The first entry of the chain that is held as a header alone and may
    /// be of the part.
    Withheld { chain: ChainId, number: Sequence },
    /// A receipt names an entry that this node does not hold.
    Behind(ChainHead),
    /// An entry that waits for another one, or for a build that reads it.
    Unjudged(EntryId),
    /// Something moved into the start of the part, and not all of its
    /// history is held.
    Moving(EntityRef),
}

/// An answer, with what the node knows it lacks to be sure of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer<T> {
    pub value: T,
    /// Empty when the answer is complete.
    pub gaps: Vec<Gap>,
}

impl<T> Answer<T> {
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.gaps.is_empty()
    }
}

/// How the node judged one entry that a walk brought.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taken {
    pub entry: EntryId,
    pub chain: ChainId,
    pub number: Option<Sequence>,
    pub verdict: Verdict,
}

/// One walk from one source, on the asker's side. It holds nothing that is
/// worth keeping: a new one goes on where a lost one stopped.
#[derive(Debug)]
pub struct Walk {
    root: Root,
    source: PublicKey,
    stage: Stage,
    /// The entries to list for a chain of which the source knew no entry
    /// this node listed: older ones too, and at last none.
    known: BTreeMap<ChainId, Vec<EntryId>>,
    /// The entries this source gave of a chain where it lacks some that this
    /// node listed. It knows these, so they are listed too.
    shared: BTreeMap<ChainId, BTreeSet<EntryId>>,
    /// The starts whose members were asked for in this walk.
    refreshed: BTreeSet<EntityRef>,
    queue: Vec<EntityRef>,
    listing: BTreeSet<EntityRef>,
    named: Vec<Name>,
    after: Option<Name>,
    space: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Entries,
    Members,
    Named,
    Done,
}

/// An entry to name to a source, in the order they are named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Name {
    /// Whether the node holds it and cannot judge it.
    rests: bool,
    chain: ChainId,
    number: Sequence,
    entry: EntryId,
}

impl Walk {
    /// Whether there is nothing more to ask this source.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.stage == Stage::Done
    }
}

/// One part of a root this node copies.
#[derive(Debug, Clone, Default)]
struct Held {
    extent: Extent,
    /// What is contained in the start of a [`Part::Under`], as a source on
    /// the owner's list found it. The extent speaks of these.
    members: BTreeSet<EntityRef>,
    /// Members whose history is not asked for yet.
    joining: BTreeSet<EntityRef>,
    /// Members whose history is on its way, and how far it is.
    batch: Option<(BTreeSet<EntityRef>, Extent)>,
    /// Entities that are no longer members and whose content is to go.
    leaving: BTreeSet<EntityRef>,
}

type Places = BTreeSet<(ChainId, Sequence, EntryId)>;

#[derive(Debug, Default)]
pub(super) struct Walks {
    wants: BTreeMap<Root, BTreeSet<Part>>,
    held: BTreeMap<Root, BTreeMap<Part, Held>>,
    /// The chains that a node on the owner's list gave an entry of. This
    /// node may not be shown what names the signer of one, and a header there
    /// can hide a change all the same.
    given: BTreeMap<Root, BTreeSet<ChainId>>,
    /// The entries held whole, by each part they are of.
    index: BTreeMap<(Root, Part), Places>,
    /// The chains with an entry held whole that is no change.
    stating: BTreeMap<Root, BTreeSet<ChainId>>,
}

/// The parts one entry is listed under.
fn parts_of(content: &Content) -> Vec<Part> {
    let mut parts = Vec::new();
    if content.is_open_evidence() {
        parts.push(Part::Evidence);
    }
    if let Content::Change(change) = content {
        parts.push(Part::Of(Scope::Type(change.ty.plain())));
        parts.push(Part::subject(&change.ty, &change.subject));
        if change.entity().is_some() {
            parts.push(Part::Of(Scope::Root));
        }
    }
    parts
}

const fn change_of(kept: &Kept) -> Option<&Change> {
    match &kept.body {
        Body::Read(Content::Change(change)) => Some(change),
        _ => None,
    }
}

/// Whether `kept`, held whole, is of `part`. `members` is what is contained
/// in the start of a [`Part::Under`].
fn is_of(kept: &Kept, part: &Part, members: &BTreeSet<EntityRef>) -> bool {
    match (part, &kept.body) {
        (_, Body::Withheld) => false,
        (Part::All, _) => true,
        (Part::Evidence, Body::Read(content)) => content.is_open_evidence(),
        (Part::Of(scope), Body::Read(Content::Change(change))) => {
            scope.covers(&change.ty, &change.subject)
        }
        (Part::Under(_), Body::Read(Content::Change(change))) => change
            .entity()
            .is_some_and(|entity| members.contains(&entity)),
        (Part::These(these), Body::Read(Content::Change(change))) => change
            .entity()
            .is_some_and(|entity| these.contains(&entity)),
        _ => false,
    }
}

/// Whether one of `rights` covers all of `part`.
fn may_read(rights: &[Part], part: &Part) -> bool {
    let covered = |part: &Part| rights.iter().any(|right| part.is_within(right));
    match part {
        Part::Evidence => !rights.is_empty(),
        Part::These(these) => these.iter().all(|entity| {
            covered(&Part::subject(
                &entity.ty,
                &Subject::Entity(entity.id.clone()),
            ))
        }),
        part => covered(part),
    }
}

/// The key of a note about `part` of `root`.
fn note_key(root: &Root, kind: u8, part: Option<&Part>) -> Vec<u8> {
    let mut key = root.to_string().into_bytes();
    key.push(0);
    key.push(kind);
    if let Some(part) = part {
        key.extend(Part::encode_all(&BTreeSet::from([part.clone()])));
    }
    key
}

const WANTS: u8 = b'w';
const GIVEN: u8 = b'g';
const EXTENT: u8 = b'e';
const BATCH: u8 = b'b';
const MEMBERS: u8 = b'm';

/// What the notes of a node say of its walks.
fn read_note(walks: &mut Walks, key: &[u8], value: &[u8]) -> Result<(), Malformed> {
    let unknown = || Malformed::Invalid("a note of a known kind");
    let split = key.iter().position(|byte| *byte == 0).ok_or_else(unknown)?;
    let (root, rest) = key.split_at(split);
    let root = Root::parse(std::str::from_utf8(root).map_err(|_| Malformed::NotUtf8("the root"))?)?;
    let (kind, part) = rest
        .get(1..)
        .and_then(<[u8]>::split_first)
        .ok_or_else(unknown)?;
    if *kind == WANTS {
        walks.wants.insert(root, Part::decode_all(value)?);
        return Ok(());
    }
    if *kind == GIVEN {
        let chain = std::str::from_utf8(part).map_err(|_| Malformed::NotUtf8("a chain"))?;
        let chain = ChainId::parse(chain)?;
        walks.given.entry(root).or_default().insert(chain);
        return Ok(());
    }
    let part = Part::decode_all(part)?.pop_first().ok_or_else(unknown)?;
    let held = walks.held.entry(root).or_default().entry(part).or_default();
    match *kind {
        EXTENT => held.extent = Extent::decode(value)?,
        BATCH => held.batch.get_or_insert_default().1 = Extent::decode(value)?,
        MEMBERS => {
            let mut sets = decode_refs(value)?.into_iter();
            let mut next = || sets.next().ok_or_else(unknown);
            held.members = next()?;
            held.joining = next()?;
            held.leaving = next()?;
            let batch = next()?;
            if !batch.is_empty() {
                held.batch.get_or_insert_default().0 = batch;
            }
        }
        _ => return Err(unknown()),
    }
    Ok(())
}

/// What to note of how far a part is known.
fn extents_of(root: &Root, part: &Part, held: &Held) -> Vec<Note> {
    let batch = held.batch.as_ref();
    vec![
        (
            note_key(root, EXTENT, Some(part)),
            Some(held.extent.encode()),
        ),
        (
            note_key(root, BATCH, Some(part)),
            batch.map(|(_, extent)| extent.encode()),
        ),
    ]
}

/// All there is to note of a part.
fn notes_of(root: &Root, part: &Part, held: &Held) -> Vec<Note> {
    let batch = held.batch.as_ref();
    let none = BTreeSet::new();
    let mut notes = extents_of(root, part, held);
    if matches!(part, Part::Under(_)) {
        notes.push((
            note_key(root, MEMBERS, Some(part)),
            Some(encode_refs(&[
                &held.members,
                &held.joining,
                &held.leaving,
                batch.map_or(&none, |(these, _)| these),
            ])),
        ));
    }
    notes
}

impl Held {
    /// The extents, each with the part it speaks of. A batch of members is a
    /// part of its own until its history is held.
    fn spans<'a>(&'a self, part: &'a Part) -> impl Iterator<Item = (Part, &'a Extent)> {
        std::iter::once((part.clone(), &self.extent)).chain(
            self.batch
                .iter()
                .map(|(these, extent)| (Part::These(these.clone()), extent)),
        )
    }

    /// Everything the source found in the start: the members, and those whose
    /// history is still to come.
    fn found(&self) -> BTreeSet<EntityRef> {
        let coming = self.batch.iter().flat_map(|(these, _)| these);
        self.members
            .iter()
            .chain(&self.joining)
            .chain(coming)
            .cloned()
            .collect()
    }

    fn is_settled(&self) -> bool {
        self.joining.is_empty() && self.batch.is_none()
    }
}

impl Walks {
    pub(super) fn read(notes: Vec<Noted>) -> Result<Self, JournalError> {
        let mut walks = Self::default();
        for (key, value) in notes {
            read_note(&mut walks, &key, &value)
                .map_err(|malformed| JournalError(format!("a note is damaged: {malformed}")))?;
        }
        Ok(walks)
    }

    /// Lists an entry held whole under each part it is of.
    pub(super) fn index(&mut self, kept: &Kept) {
        let place = (kept.chain, kept.number, kept.id);
        match &kept.body {
            Body::Read(content) => {
                for part in parts_of(content) {
                    self.index
                        .entry((kept.root, part))
                        .or_default()
                        .insert(place);
                }
                if !matches!(content, Content::Change(_)) {
                    self.stating
                        .entry(kept.root)
                        .or_default()
                        .insert(kept.chain);
                }
            }
            Body::Withheld | Body::Unread(_) | Body::Malformed(_) => {}
        }
    }

    fn unlist(&mut self, kept: &Kept) {
        let Body::Read(content) = &kept.body else {
            return;
        };
        for part in parts_of(content) {
            let key = (kept.root, part);
            if let Some(places) = self.index.get_mut(&key) {
                places.remove(&(kept.chain, kept.number, kept.id));
                if places.is_empty() {
                    self.index.remove(&key);
                }
            }
        }
    }

    fn places(&self, root: &Root, part: &Part) -> Option<&Places> {
        self.index.get(&(*root, part.clone()))
    }

    /// The entries of `part` in `chain` past `after`, by number.
    fn line<'a>(
        &'a self,
        root: &Root,
        part: &Part,
        chain: ChainId,
        after: Option<Sequence>,
    ) -> impl Iterator<Item = (Sequence, EntryId)> + use<'a> {
        let from = after.map_or(Some(Sequence::FIRST), Sequence::next);
        self.places(root, part)
            .into_iter()
            .filter_map(move |places| {
                from.map(|from| places.range((chain, from, EntryId::LEAST)..))
            })
            .flatten()
            .take_while(move |(of, _, _)| *of == chain)
            .map(|(_, number, id)| (*number, *id))
    }

    /// As [`Walks::line`] for any part, where `members` is what is contained
    /// in the start of a [`Part::Under`]. It takes steps for the members and
    /// for the entries it gives, and none for the others of the chain.
    fn line_of<'a>(
        &'a self,
        engine: &'a Engine,
        root: &Root,
        part: &Part,
        members: &BTreeSet<EntityRef>,
        chain: ChainId,
        after: Option<Sequence>,
    ) -> Box<dyn Iterator<Item = (Sequence, EntryId)> + 'a> {
        let these = match part {
            Part::All => return Box::new(engine.line(&chain, after)),
            Part::Under(_) => members,
            Part::These(these) => these,
            part => return Box::new(self.line(root, part, chain, after)),
        };
        let mut lines: Vec<_> = these
            .iter()
            .map(|entity| {
                let one = Part::subject(&entity.ty, &Subject::Entity(entity.id.clone()));
                self.line(root, &one, chain, after)
            })
            .collect();
        let mut next: BTreeSet<_> = lines
            .iter_mut()
            .enumerate()
            .filter_map(|(line, entries)| Some((entries.next()?, line)))
            .collect();
        Box::new(std::iter::from_fn(move || {
            let (entry, line) = next.pop_first()?;
            if let Some(after) = lines.get_mut(line).and_then(Iterator::next) {
                next.insert((after, line));
            }
            Some(entry)
        }))
    }

    /// The chains with an entry of `part`.
    fn chains(&self, root: &Root, part: &Part, into: &mut BTreeSet<ChainId>) {
        let Some(places) = self.places(root, part) else {
            return;
        };
        let mut next = places.first();
        while let Some((chain, _, _)) = next {
            into.insert(*chain);
            // NOTE(ts): a step for each chain and none for each entry.
            next = places
                .range((*chain, Sequence::LAST, EntryId::LEAST)..)
                .find(|(other, _, _)| other != chain);
        }
    }

    fn parts(&self, root: &Root) -> impl Iterator<Item = (&Part, &Held)> {
        self.held.get(root).into_iter().flatten()
    }

    /// Whether `part` is one this node still copies, or a piece of one.
    fn is_wanted(&self, root: &Root, part: &Part) -> bool {
        *part == Part::Evidence
            || self
                .wants
                .get(root)
                .is_some_and(|wants| wants.iter().any(|want| part.is_within(want)))
    }
}

/// What a node lacks.
impl<J: Journal, S: Signer> Node<J, S> {
    /// The number up to which `extent` explains every header of `chain`.
    /// A source spoke of one branch, so past a fork it explains none.
    fn floor(&self, chain: &ChainId, extent: &Extent) -> Option<Sequence> {
        let upto = *extent.upto.get(chain)?;
        self.engine.fork_point(chain).map_or(Some(upto), |fork| {
            fork.previous().map(|last| last.min(upto))
        })
    }

    /// Whether `extent` says that a header hides nothing of its part.
    fn explains(&self, extent: &Extent, chain: &ChainId, number: Sequence, id: &EntryId) -> bool {
        Some(number) <= self.floor(chain, extent) || extent.outside.contains(id)
    }

    /// The first header of `chain` that `extent` does not explain.
    fn first_unexplained(&self, chain: &ChainId, extent: &Extent) -> Option<Sequence> {
        self.engine
            .withheld(chain, self.floor(chain, extent))
            .find(|(_, id)| !extent.outside.contains(id))
            .map(|(number, _)| number)
    }

    /// The last number of `chain` before a fork.
    fn last_unforked(&self, chain: &ChainId) -> Option<Sequence> {
        self.engine.fork_point(chain).map_or_else(
            || self.engine.last(chain).map(|head| head.number),
            Sequence::previous,
        )
    }

    /// The number up to which this node has everything of a part.
    fn front(&self, chain: &ChainId, extent: &Extent) -> Option<Sequence> {
        let last = self.last_unforked(chain);
        self.first_unexplained(chain, extent)
            .map_or(last, |gap| gap.previous().min(last))
    }

    /// Whether this node founded `root`, so there was nothing before it.
    fn founded(&self, root: &Root) -> bool {
        self.engine
            .foundings(root)
            .first()
            .and_then(|id| self.engine.kept(id))
            .is_some_and(|founding| founding.root == *root && founding.key == self.key())
    }

    /// Whether `kept` waits for a statement that this node was not shown, and
    /// is itself about that statement alone, as a removal is. It can decide
    /// nothing but changes that rest on the same statement, and each of those
    /// waits too.
    fn waits_harmlessly(&self, kept: &Kept) -> bool {
        kept.statement().is_some()
            && self
                .engine
                .standing(&kept.id)
                .is_some_and(|now| matches!(now.verdict, Verdict::Pending(Awaiting::Statement(_))))
    }

    /// Whether this node keeps entries under `root`: it founded it, or it was
    /// told to copy it.
    ///
    /// Nothing under a root brings the root in. Anyone can found one, list
    /// this node's key in it and sign a grant to it, so a grant is a reason to
    /// ask a person and none to store anything.
    #[must_use]
    pub fn copies(&self, root: &Root) -> bool {
        self.walks.wants.contains_key(root) || self.founded(root)
    }

    /// The root of the lender, when `kept` is an offer that nobody here asked
    /// for. Anyone can found a principal and offer its node to anyone. An
    /// offer is taken when this node was told to copy the lender's root, as
    /// when a person takes up an invitation, or when a node of the owner gave
    /// it in a walk.
    pub(super) fn uninvited(&self, kept: &Kept) -> Option<Root> {
        let Some(Statement::Lending(lending)) = kept.statement() else {
            return None;
        };
        let lender = Root::Principal(lending.lender);
        let is_given = self
            .walks
            .given
            .get(&kept.root)
            .is_some_and(|given| given.contains(&kept.chain));
        (!is_given && kept.key != self.key() && !self.copies(&lender)).then_some(lender)
    }

    /// What this node lacks to know all of `part` by `extent`.
    fn gaps_by(
        &self,
        root: &Root,
        part: &Part,
        members: &BTreeSet<EntityRef>,
        extent: &Extent,
    ) -> BTreeSet<Gap> {
        let mut gaps = BTreeSet::new();
        if !extent.walked && !self.founded(root) {
            gaps.insert(Gap::NeverWalked);
        }
        // NOTE(ts): a chain whose signer nothing names, and that no node of
        // the owner gave, is left out. Anyone can sign one, and it would make
        // every answer unsure for good.
        let mut chains: BTreeSet<ChainId> = self.engine.chains_under(root).into_iter().collect();
        chains.extend(self.walks.given.get(root).into_iter().flatten());
        for chain in &chains {
            if let Some(number) = self.first_unexplained(chain, extent) {
                gaps.insert(Gap::Withheld {
                    chain: *chain,
                    number,
                });
            }
            // NOTE(ts): an entry held whole that is not of the part leaves no
            // gap in it. One that is not linked, or that this build does not
            // read, may hide one that is.
            gaps.extend(
                self.engine
                    .unjudged(chain)
                    .filter(|id| {
                        self.engine.kept(id).is_some_and(|kept| {
                            !self.engine.is_linked(id)
                                || kept.is_full() && kept.is_hidden()
                                || is_of(kept, part, members) && !self.waits_harmlessly(kept)
                        })
                    })
                    .map(|id| Gap::Unjudged(*id)),
            );
        }
        gaps.extend(
            self.engine
                .reported(root)
                .filter(|head| {
                    !self.engine.is_linked(&head.entry)
                        && Some(head.number) > self.floor(&head.chain, extent)
                })
                .map(|head| Gap::Behind(*head)),
        );
        gaps
    }

    /// The entities that this node shows in `start`, that its last source did
    /// not, and of which it holds an entry that the source did not have. One
    /// without such an entry is shown there for want of a later change.
    fn moved_in(&self, root: &Root, start: &EntityRef, held: &Held) -> BTreeSet<EntityRef> {
        self.moved_by(root, start, held)
            .into_iter()
            .map(|(entity, _)| entity)
            .collect()
    }

    /// The entries that [`Node::moved_in`] goes by, each with its entity.
    fn moved_by(
        &self,
        root: &Root,
        start: &EntityRef,
        held: &Held,
    ) -> Vec<(EntityRef, (ChainId, Sequence, EntryId))> {
        let own = self.tree.under(*root, start);
        let found = held.found();
        own.these
            .difference(&found)
            .flat_map(|entity| {
                let one = Part::subject(&entity.ty, &Subject::Entity(entity.id.clone()));
                self.walks
                    .places(root, &one)
                    .into_iter()
                    .flatten()
                    .filter(|(chain, number, id)| {
                        !self.explains(&held.extent, chain, *number, id)
                            && self
                                .engine
                                .standing(id)
                                .is_some_and(|now| now.verdict == Verdict::Accepted)
                    })
                    .map(|place| (entity.clone(), *place))
            })
            .collect()
    }

    /// What this node knows it lacks to know all of `part` of `root`. Empty
    /// when it holds everything of it that the last source it walked did,
    /// and nothing it has seen since says there is more.
    #[must_use]
    pub fn gaps(&self, root: &Root, part: &Part) -> Vec<Gap> {
        let part = part.plain();
        let own = match &part {
            Part::Under(start) => Some(self.tree.under(*root, start)),
            _ => None,
        };
        let none = BTreeSet::new();
        let own = own.as_ref().map_or(&none, |own| &own.these);
        let mut best: Option<BTreeSet<Gap>> = None;
        for (held_part, held) in self.walks.parts(root) {
            if !self.walks.is_wanted(root, held_part) {
                continue;
            }
            let mut members = own;
            let mut gaps = BTreeSet::new();
            if *held_part == part {
                if let Part::Under(start) = &part {
                    members = &held.members;
                    if !held.is_settled() || !self.moved_in(root, start, held).is_empty() {
                        gaps.insert(Gap::Moving(start.clone()));
                    }
                }
            } else if !part.is_within(held_part) && !is_member(&part, held_part, held) {
                continue;
            }
            gaps.extend(self.gaps_by(root, &part, members, &held.extent));
            if best.as_ref().is_none_or(|best| gaps.len() < best.len()) {
                best = Some(gaps);
            }
        }
        let mut gaps = best.unwrap_or_else(|| self.gaps_by(root, &part, own, &Extent::default()));
        if part != Part::Evidence && part != Part::All {
            gaps.extend(self.gaps(root, &Part::Evidence));
        }
        gaps.into_iter().collect()
    }

    /// The entities and edges of `part` that have a value in any field, each
    /// with its type at the root's level.
    #[must_use]
    pub fn list(&self, root: Root, part: &Part) -> Answer<Vec<(TypeName, Subject)>> {
        let part = part.plain();
        let members = match &part {
            Part::Under(start) => match self.walks.parts(&root).find(|(held, _)| **held == part) {
                Some((_, held)) => {
                    let mut members = held.members.clone();
                    members.extend(self.moved_in(&root, start, held));
                    members
                }
                None => self.tree.under(root, start).these.clone(),
            },
            _ => BTreeSet::new(),
        };
        let value = self
            .state
            .subjects(root)
            .filter(|(ty, subject)| match &part {
                Part::All => true,
                Part::Evidence => false,
                Part::Of(scope) => scope.covers(ty, subject),
                Part::Under(_) | Part::These(_) => {
                    let Subject::Entity(id) = subject else {
                        return false;
                    };
                    let entity = EntityRef {
                        ty: (*ty).clone(),
                        id: id.clone(),
                    };
                    members.contains(&entity)
                        || matches!(&part, Part::These(these) if these.contains(&entity))
                }
            })
            .filter_map(|(ty, subject)| {
                let at = self.levels.of(&root, &ty.package)?;
                self.state
                    .is_live(root, ty, subject, at)
                    .then(|| (at_major(ty, at.level), subject.clone()))
            })
            .collect();
        Answer {
            value,
            gaps: self.gaps(&root, &part),
        }
    }
}

fn at_major(ty: &TypeName, major: u32) -> TypeName {
    TypeName {
        major,
        ..ty.clone()
    }
}

/// Whether `part` is one entity that is held as a member of `held_part`.
fn is_member(part: &Part, held_part: &Part, held: &Held) -> bool {
    let (
        Part::Under(_),
        Part::Of(Scope::Subject {
            ty,
            subject: Subject::Entity(id),
        }),
    ) = (held_part, part)
    else {
        return false;
    };
    held.members.contains(&EntityRef {
        ty: ty.clone(),
        id: id.clone(),
    })
}
