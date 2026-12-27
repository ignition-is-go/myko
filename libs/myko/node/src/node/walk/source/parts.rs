//! The parts of an ask, gone through one after another and never kept.
//!
//! An ask can name more parts than there is room for in any other form than
//! its own bytes. So each question about them is one pass, which can stop after
//! any of them. What it is asked of is few, and is there at once.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    AskCursor, AskItem, ChainId, EntityRef, EntryId, Part, Root, Scope, Sequence, Signer, Spots,
    Subject,
};
use myko_journal::Journal;

use super::{
    super::{change_of, facts::Labels, is_of, may_read},
    COPIED, Rights, Work,
};
use crate::{node::Node, standing::Kept, tree::Tree};

/// How many parts are read before they are looked at together.
const TOGETHER: usize = 1024;
/// Of fewer than this the one is held against the other each by each.
const FEW: usize = 8;
/// How often a part can be held against an entry in the time that one is read.
const COMPARED: usize = 32;

/// What comes by in a pass.
#[derive(Debug)]
pub(super) enum What {
    /// Any part but a [`Part::These`].
    Part(Part),
    /// The start of a [`Part::These`], its entities and its end.
    These(u64),
    Entity(EntityRef),
    End,
}

/// One pass over the parts of an ask.
#[derive(Debug)]
pub(super) struct Pass {
    at: AskCursor,
    /// The place in the ask of the part that comes next.
    next: u64,
    /// How many entities are left of the part that is gone through.
    open: Option<u64>,
}

impl Pass {
    pub(super) const fn new(parts: AskCursor) -> Self {
        Self {
            at: parts,
            next: 0,
            open: None,
        }
    }

    /// What comes next, and the place of its part in the ask.
    fn next(&mut self, body: &[u8]) -> Option<(u64, What)> {
        let now = self.next.saturating_sub(1);
        if self.open == Some(0) {
            self.open = None;
            return Some((now, What::End));
        }
        if !self.at.is_in_parts() {
            return None;
        }
        // NOTE(ts): the ask was gone through before, so it is well formed.
        match self.at.next(body).ok()?? {
            AskItem::Entity(entity) => {
                self.open = self.open.map(|left| left.saturating_sub(1));
                Some((now, What::Entity(entity)))
            }
            AskItem::Part(part) => {
                self.next = self.next.saturating_add(1);
                Some((self.next.saturating_sub(1), What::Part(part)))
            }
            AskItem::These(count) => {
                self.open = Some(count);
                self.next = self.next.saturating_add(1);
                Some((self.next.saturating_sub(1), What::These(count)))
            }
            _ => None,
        }
    }

    /// The next ones, as many as there is work for. Empty at the end.
    fn some(&mut self, body: &[u8], work: &mut Work) -> Vec<(u64, What)> {
        let most = work.left().clamp(1, TOGETHER);
        let from = self.at.offset();
        let mut some = Vec::new();
        let mut copied = 0;
        while some.len().max(copied) < most
            && let Some(one) = self.next(body)
        {
            some.push(one);
            copied = self.at.offset().saturating_sub(from) / COPIED;
        }
        work.spend(some.len().max(copied));
        some
    }
}

/// What was found of the parts of an ask.
#[derive(Debug, Default)]
pub(super) struct Asked {
    /// A bit for each part that the asker may not read. Those past the end it
    /// may.
    denied: Vec<u8>,
    /// Those of which this node has all from the founding of the root on.
    pub(super) walked: Vec<u64>,
    /// How many parts and entities there are.
    pub(super) count: usize,
    /// Whether [`Part::All`] is asked for and may be.
    pub(super) all: bool,
    /// The same for some [`Part::Under`].
    pub(super) under: bool,
}

impl Asked {
    fn deny(&mut self, place: u64) {
        let (at, bit) = Self::bit(place);
        if self.denied.len() <= at {
            self.denied.resize(at.saturating_add(1), 0);
        }
        if let Some(byte) = self.denied.get_mut(at) {
            *byte |= bit;
        }
    }

    fn has(&self, place: u64) -> bool {
        let (at, bit) = Self::bit(place);
        self.denied.get(at).is_none_or(|byte| byte & bit == 0)
    }

    fn bit(place: u64) -> (usize, u8) {
        let at = usize::try_from(place >> 3).unwrap_or(usize::MAX);
        (at, 1 << (place & 7))
    }
}

/// The first pass: which parts the asker is answered about, and which of them
/// this node has all of.
#[derive(Debug)]
pub(super) struct Survey {
    pass: Pass,
    these: Option<Surveyed>,
    /// As [`super::super::Walks::turn`].
    turn: u64,
    asked: Asked,
}

/// What is true of all the entities so far of a [`Part::These`].
#[derive(Debug)]
struct Surveyed {
    may: bool,
    /// The same of this node.
    own: bool,
    around: Vec<bool>,
}

/// Which chains the parts speak for. See [`Node::weigh`].
#[derive(Debug)]
pub(super) struct Weigh {
    pass: Pass,
    turn: u64,
    around: Vec<bool>,
    /// What explained nothing more of any of the chains: the parts that were
    /// noted for, and whether labels do too.
    seen: BTreeSet<(Vec<bool>, bool)>,
}

/// Which parts some entries are outside of. See [`Node::sort_out`].
#[derive(Debug)]
pub(super) struct Outside {
    pass: Pass,
    turn: u64,
    around: Vec<bool>,
    /// Which of the entries are of the part so far.
    hits: Vec<bool>,
}

/// One entry of those that a pass is about.
#[derive(Debug)]
pub(super) struct Wanted {
    pub(super) id: EntryId,
    /// Whether it is of a part that is asked for.
    pub(super) is_asked: bool,
}

/// Which of some entries are of a part that is asked for. See
/// [`Node::find_asked`].
#[derive(Debug)]
pub(super) struct Find {
    pass: Pass,
    above: Above,
}

impl Find {
    pub(super) fn new(parts: AskCursor) -> Self {
        Self {
            pass: Pass::new(parts),
            above: Above::default(),
        }
    }
}

/// What the entities of some entries are contained in, at any depth, each of
/// those once.
///
/// It is as it was when it was looked up, and is kept until the pass is over.
/// What moves meanwhile moves after these entries were looked at, as it could
/// after the reply. If a slice looked it up anew, a deep one would leave no room
/// for the parts.
#[derive(Debug, Default)]
struct Above {
    places: BTreeMap<EntityRef, usize>,
    nodes: Vec<Inside>,
    /// How many of the entries were looked up.
    next: usize,
    /// The entity whose container is looked up next.
    climb: Option<usize>,
}

/// What is in one entity.
#[derive(Debug)]
struct Inside {
    entity: EntityRef,
    /// The places of the entities in it, and of the entries that change it.
    entities: Vec<usize>,
    entries: Vec<usize>,
}

impl Above {
    fn place(&mut self, entity: &EntityRef) -> (usize, bool) {
        if let Some(place) = self.places.get(entity) {
            return (*place, false);
        }
        let place = self.nodes.len();
        self.places.insert(entity.clone(), place);
        self.nodes.push(Inside {
            entity: entity.clone(),
            entities: Vec::new(),
            entries: Vec::new(),
        });
        (place, true)
    }

    /// Goes on to look up what the entries are in. `entity` says which entity
    /// the one at a place changes, and is `None` past the last. Answers whether
    /// that is known of all.
    fn look_up(
        &mut self,
        (root, tree): (&Root, &Tree),
        entity: impl Fn(usize) -> Option<Option<EntityRef>>,
        work: &mut Work,
    ) -> bool {
        loop {
            let Some(at) = self.climb else {
                let Some(entity) = entity(self.next) else {
                    return true;
                };
                if work.is_over() {
                    return false;
                }
                work.spend(1);
                if let Some(entity) = entity {
                    let (place, is_new) = self.place(&entity);
                    self.climb = is_new.then_some(place);
                    if let Some(node) = self.nodes.get_mut(place) {
                        node.entries.push(self.next);
                    }
                }
                self.next = self.next.saturating_add(1);
                continue;
            };
            if work.is_over() {
                return false;
            }
            work.spend(1);
            self.climb = None;
            let node = self.nodes.get(at);
            if let Some(container) = node.and_then(|node| tree.container(*root, &node.entity)) {
                let (place, is_new) = self.place(container);
                self.climb = is_new.then_some(place);
                if let Some(node) = self.nodes.get_mut(place) {
                    node.entities.push(at);
                }
            }
        }
    }

    /// Takes out the entries of what is in `start`.
    fn take(&mut self, start: &EntityRef, work: &mut Work) -> Vec<usize> {
        let mut found = Vec::new();
        let mut open: Vec<_> = self.places.get(start).copied().into_iter().collect();
        while let Some(node) = open.pop().and_then(|place| self.nodes.get_mut(place)) {
            work.spend(1);
            found.append(&mut node.entries);
            open.append(&mut node.entities);
        }
        found
    }
}

/// Something that nobody said a word about, with the place of a part.
pub(super) struct Hidden<'a> {
    pub(super) kept: &'a Kept,
    pub(super) was_full: bool,
}

fn covers(scope: &Scope, entity: &EntityRef) -> bool {
    match scope {
        Scope::Root => true,
        Scope::Type(ty) => ty.is_same_type(&entity.ty),
        Scope::Subject { ty, subject } => {
            ty.is_same_type(&entity.ty)
                && matches!(subject, Subject::Entity(id) if *id == entity.id)
        }
    }
}

/// Whether `held` covers `entity`, which is one of a [`Part::These`]. Of another
/// one of those it has to be the same, so as many as there are.
fn is_around(held: &Part, entity: &EntityRef) -> bool {
    match held {
        Part::All => true,
        Part::Of(scope) => covers(scope, entity),
        Part::These(these) => these.contains(entity),
        Part::Evidence | Part::Mine | Part::Under(_) => false,
    }
}

fn has_length(these: &BTreeSet<EntityRef>, count: u64) -> bool {
    u64::try_from(these.len()) == Ok(count)
}

/// The entity that `part` is about, when it is one.
fn entity_of(part: &Part) -> Option<EntityRef> {
    match part {
        Part::Of(Scope::Subject {
            ty,
            subject: Subject::Entity(id),
        }) => Some(EntityRef {
            ty: ty.clone(),
            id: id.clone(),
        }),
        _ => None,
    }
}

/// Whether an entry held whole is a change of `entity`.
fn is_change_of(kept: &Kept, entity: &EntityRef) -> bool {
    change_of(kept).is_some_and(|change| {
        entity.ty.is_same_type(&change.ty)
            && matches!(&change.subject, Subject::Entity(id) if *id == entity.id)
    })
}

/// Entries by what a part may name them by, so that many parts can be held
/// against many entries. What it finds is looked at once more.
#[derive(Default)]
struct Names<'a> {
    by: BTreeMap<&'a str, Vec<usize>>,
    /// Those that anything else than a name decides about.
    always: Vec<usize>,
}

impl<'a> Names<'a> {
    fn add(&mut self, at: usize, kept: &'a Kept) {
        let Some(change) = change_of(kept) else {
            return;
        };
        let id = match &change.subject {
            Subject::Entity(id) => id,
            Subject::Edge { from, .. } => &from.id,
        };
        for name in [&**id, &*change.ty.name] {
            let these = self.by.entry(name).or_default();
            if these.last() != Some(&at) {
                these.push(at);
            }
        }
    }

    fn of(&self, what: &What) -> &[usize] {
        let name = match what {
            What::Part(Part::Of(Scope::Type(ty))) => &*ty.name,
            What::Part(Part::Of(Scope::Subject { subject, .. })) => match subject {
                Subject::Entity(id) => id,
                Subject::Edge { from, .. } => &*from.id,
            },
            What::Part(Part::Under(entity)) | What::Entity(entity) => &*entity.id,
            What::Part(Part::All | Part::Evidence | Part::Of(Scope::Root)) => {
                return &self.always;
            }
            What::Part(Part::Mine | Part::These(_)) | What::These(_) | What::End => return &[],
        };
        self.by.get(name).map_or(&[], Vec::as_slice)
    }
}

/// Whether `kept` is of what came by. What is in the start of a
/// [`Part::Under`] is left out.
fn is_in(kept: &Kept, what: &What) -> bool {
    static NONE: BTreeSet<EntityRef> = BTreeSet::new();
    match what {
        What::Part(Part::Under(entity)) | What::Entity(entity) => is_change_of(kept, entity),
        What::Part(part) => is_of(kept, part, &NONE),
        What::These(_) | What::End => false,
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    pub(super) fn survey(&self, parts: &AskCursor) -> Survey {
        Survey {
            pass: Pass::new(parts.clone()),
            these: None,
            turn: self.walks.turn,
            asked: Asked::default(),
        }
    }

    /// Goes on with the first pass. Answers with what it found at its end.
    pub(super) fn look_over(
        &self,
        root: &Root,
        (body, parts): (&[u8], &AskCursor),
        rights: &Rights,
        survey: &mut Survey,
        work: &mut Work,
    ) -> Option<Asked> {
        if survey.turn != self.walks.turn {
            *survey = self.survey(parts);
        }
        let founded = self.founded(root);
        let held = if founded {
            0
        } else {
            self.walks.parts(root).count()
        };
        loop {
            let some = survey.pass.some(body, work);
            if some.is_empty() {
                return Some(std::mem::take(&mut survey.asked));
            }
            work.spend(some.len().saturating_mul(held) / FEW);
            for (place, what) in some {
                survey.asked.count = survey.asked.count.saturating_add(1);
                self.look_at(root, rights, founded, survey, place, &what);
            }
            if work.is_over() {
                return None;
            }
        }
    }

    fn look_at(
        &self,
        root: &Root,
        rights: &Rights,
        founded: bool,
        survey: &mut Survey,
        place: u64,
        what: &What,
    ) {
        let asked = &mut survey.asked;
        match what {
            What::Part(part) => {
                if !may_read(&rights.theirs, part) {
                    asked.deny(place);
                    return;
                }
                asked.all |= *part == Part::All;
                asked.under |= matches!(part, Part::Under(_));
                // What is about the asker can be anywhere.
                let part = if *part == Part::Mine {
                    &Part::All
                } else {
                    part
                };
                if may_read(&rights.own, part) && (founded || self.is_walked(root, part)) {
                    asked.walked.push(place);
                }
            }
            What::These(count) => {
                let around = if founded {
                    Vec::new()
                } else {
                    self.walks
                        .parts(root)
                        .map(|(held, extent)| {
                            extent.walked
                                && match held {
                                    Part::These(these) => has_length(these, *count),
                                    Part::All | Part::Of(_) | Part::Under(_) => true,
                                    Part::Evidence | Part::Mine => false,
                                }
                        })
                        .collect()
                };
                survey.these = Some(Surveyed {
                    may: true,
                    own: true,
                    around,
                });
            }
            What::Entity(entity) => {
                let Some(these) = &mut survey.these else {
                    return;
                };
                let read = |rights: &[Part]| {
                    rights.iter().any(|right| match right {
                        Part::All => true,
                        Part::Of(scope) => covers(scope, entity),
                        _ => false,
                    })
                };
                these.may &= read(&rights.theirs);
                these.own &= read(&rights.own);
                for ((held, _), is_so) in self.walks.parts(root).zip(&mut these.around) {
                    *is_so = *is_so
                        && match held {
                            Part::Under(start) => self.tree.followed(*root, start).contains(entity),
                            held => is_around(held, entity),
                        };
                }
            }
            What::End => {
                let Some(these) = survey.these.take() else {
                    return;
                };
                if !these.may {
                    asked.deny(place);
                } else if these.own && (founded || these.around.contains(&true)) {
                    asked.walked.push(place);
                }
            }
        }
    }

    /// Whether this node has all of `part`, which is no [`Part::These`], from
    /// the founding of the root on.
    fn is_walked(&self, root: &Root, part: &Part) -> bool {
        self.walks.parts(root).any(|(held, extent)| {
            extent.walked
                && (part.is_within(held)
                    || match (held, part) {
                        // NOTE(ts): what a part follows starts from what it is
                        // about, and all of that is followed there too.
                        (Part::Under(around), Part::Under(start)) => {
                            self.tree.followed(*root, around).contains(start)
                        }
                        (Part::Under(around), part) => entity_of(part).is_some_and(|entity| {
                            self.tree.followed(*root, around).contains(&entity)
                        }),
                        _ => false,
                    })
        })
    }

    /// Goes on to find which of `wanted` are of a part that is asked for. They
    /// are the same ones for all of a pass. Answers whether that is known.
    pub(super) fn find_asked<'w>(
        &self,
        root: &Root,
        body: &[u8],
        asked: &Asked,
        find: &mut Find,
        wanted: impl Iterator<Item = &'w mut Wanted>,
        work: &mut Work,
    ) -> bool {
        let wanted: Vec<_> = wanted.collect();
        if asked.under {
            let entity = |at: usize| {
                let one = wanted.get(at)?;
                let kept = self.engine.kept(&one.id).filter(|_| !one.is_asked);
                Some(
                    kept.and_then(change_of)
                        .and_then(myko_entry::Change::entity),
                )
            };
            if !find.above.look_up((root, &self.tree), entity, work) || work.is_over() {
                return false;
            }
        }
        let mut left: Vec<_> = wanted
            .into_iter()
            .enumerate()
            .filter(|(_, wanted)| !wanted.is_asked)
            .filter_map(|(at, wanted)| Some((at, self.engine.kept(&wanted.id)?, wanted)))
            .filter(|(_, kept, _)| kept.is_full())
            .collect();
        work.spend(left.len() / FEW);
        loop {
            if left.is_empty() {
                return true;
            }
            let some = find.pass.some(body, work);
            if some.is_empty() {
                return true;
            }
            let parts = some.iter().filter(|(place, _)| asked.has(*place));
            let mut inside = BTreeSet::new();
            for (_, what) in parts.clone() {
                if let What::Part(Part::Under(start)) = what {
                    inside.extend(find.above.take(start, work));
                }
            }
            for (at, _, wanted) in &mut left {
                wanted.is_asked |= inside.contains(at);
            }
            if some.len().min(left.len()) <= FEW {
                work.spend(some.len().saturating_mul(left.len()) / COMPARED);
                for (_, what) in parts {
                    for (_, kept, wanted) in &mut left {
                        wanted.is_asked = wanted.is_asked || is_in(kept, what);
                    }
                }
            } else {
                work.spend(left.len());
                let mut names = Names::default();
                for (at, (_, kept, _)) in left.iter().enumerate() {
                    names.add(at, kept);
                    names.always.push(at);
                }
                let mut found = Vec::new();
                for (_, what) in parts {
                    found.extend(
                        names.of(what).iter().copied().filter(|at| {
                            left.get(*at).is_some_and(|(_, kept, _)| is_in(kept, what))
                        }),
                    );
                }
                for at in found {
                    if let Some((_, _, wanted)) = left.get_mut(at) {
                        wanted.is_asked = true;
                    }
                }
            }
            left.retain(|(_, _, wanted)| !wanted.is_asked);
            if work.is_over() {
                return left.is_empty();
            }
        }
    }

    pub(super) fn weighing(&self, parts: &AskCursor) -> Weigh {
        Weigh {
            pass: Pass::new(parts.clone()),
            turn: self.walks.turn,
            around: Vec::new(),
            seen: BTreeSet::new(),
        }
    }

    /// Goes on to take out of `chains` those that a part speaks for: with an
    /// entry of it, or with a header that may be of it. Answers whether those
    /// that are left are known to have none.
    pub(super) fn weigh(
        &self,
        root: &Root,
        (body, parts): (&[u8], &AskCursor),
        asked: &Asked,
        weigh: &mut Weigh,
        chains: &mut Vec<ChainId>,
        work: &mut Work,
    ) -> bool {
        if weigh.turn != self.walks.turn {
            *weigh = self.weighing(parts);
        }
        let held = self.walks.parts(root).count();
        loop {
            if chains.is_empty() {
                return true;
            }
            let some = weigh.pass.some(body, work);
            if some.is_empty() {
                return true;
            }
            work.spend(some.len().saturating_mul(held) / FEW);
            for (place, what) in &some {
                if asked.has(*place) {
                    self.weigh_one(root, weigh, what, chains, work);
                }
            }
            if work.is_over() {
                return false;
            }
        }
    }

    fn weigh_one(
        &self,
        root: &Root,
        weigh: &mut Weigh,
        what: &What,
        chains: &mut Vec<ChainId>,
        work: &mut Work,
    ) {
        match what {
            // What is about this node says nothing of the asker. Of the others
            // the chains were asked before.
            What::Part(Part::Mine | Part::All | Part::Under(_) | Part::These(_)) => {}
            What::Part(part) => {
                self.speaks(root, part, chains, work);
                let entity = entity_of(part);
                if let Some(entity) = &entity {
                    self.lacks_of(root, entity, chains, work);
                }
                let around = self.walks.parts(root).map(|(held, _)| part.is_within(held));
                let around = around.collect();
                self.take_unexplained(root, weigh, around, entity.is_some(), chains, work);
            }
            What::These(count) => weigh.around = self.around_these(root, *count),
            What::Entity(entity) => {
                let part = Part::subject(&entity.ty, &Subject::Entity(entity.id.clone()));
                self.speaks(root, &part, chains, work);
                self.lacks_of(root, entity, chains, work);
                self.narrow(root, &mut weigh.around, entity);
            }
            What::End => {
                let around = std::mem::take(&mut weigh.around);
                self.take_unexplained(root, weigh, around, true, chains, work);
            }
        }
    }

    /// Takes out the chains with an entry of `part`.
    fn speaks(&self, root: &Root, part: &Part, chains: &mut Vec<ChainId>, work: &mut Work) {
        if self.walks.places(root, part).is_some() {
            work.spend(chains.len() / FEW);
            chains.retain(|chain| !self.has_place(root, part, chain));
        }
    }

    pub(super) fn has_place(&self, root: &Root, part: &Part, chain: &ChainId) -> bool {
        self.walks.places(root, part).is_some_and(|places| {
            let from = (*chain, Sequence::FIRST, EntryId::LEAST);
            let first = places.range(from..).next();
            first.is_some_and(|(of, _, _)| of == chain)
        })
    }

    /// Takes out the chains with a header that is known to be of `entity`.
    fn lacks_of(
        &self,
        root: &Root,
        entity: &EntityRef,
        chains: &mut Vec<ChainId>,
        work: &mut Work,
    ) {
        if let Some(labels) = self.walks.labels.get(root) {
            for (chain, ..) in self.lacking(labels, entity) {
                work.spend(1);
                chains.retain(|other| *other != chain);
                if chains.is_empty() {
                    return;
                }
            }
        }
    }

    /// Takes out the chains with a header that none of these explains.
    fn take_unexplained(
        &self,
        root: &Root,
        weigh: &mut Weigh,
        around: Vec<bool>,
        is_labeled: bool,
        chains: &mut Vec<ChainId>,
        work: &mut Work,
    ) {
        if !weigh.seen.contains(&(around.clone(), is_labeled)) {
            let labels = self.walks.labels.get(root).filter(|_| is_labeled);
            let spots: Vec<&Spots> = self
                .walks
                .parts(root)
                .zip(&around)
                .filter(|(_, is_around)| **is_around)
                .map(|((_, extent), _)| &extent.outside)
                .chain(labels.map(Labels::known))
                .collect();
            work.spend(chains.len());
            chains.retain(|chain| self.unexplained(&spots, chain).next().is_none());
            weigh.seen.insert((around, is_labeled));
        }
    }

    /// Of each part that something is noted for, whether a [`Part::These`] of so
    /// many entities can be within it.
    fn around_these(&self, root: &Root, count: u64) -> Vec<bool> {
        self.walks
            .parts(root)
            .map(|(held, _)| match held {
                Part::All | Part::Of(_) => true,
                Part::These(these) => has_length(these, count),
                Part::Evidence | Part::Mine | Part::Under(_) => false,
            })
            .collect()
    }

    /// The same, once `entity` is known to be among them.
    fn narrow(&self, root: &Root, around: &mut [bool], entity: &EntityRef) {
        for ((held, _), is_so) in self.walks.parts(root).zip(around) {
            *is_so = *is_so && is_around(held, entity);
        }
    }

    pub(super) fn sorting(&self, parts: &AskCursor) -> Outside {
        Outside {
            pass: Pass::new(parts.clone()),
            turn: self.walks.turn,
            around: Vec::new(),
            hits: Vec::new(),
        }
    }

    /// Goes on to find which parts each of `hidden` is outside of, and says so
    /// to `is_out` by the place of the part and that of the entry. Answers
    /// whether that was all.
    ///
    /// `None` when what is noted of the parts changed, and it has to begin
    /// again.
    pub(super) fn sort_out(
        &self,
        (root, body): (&Root, &[u8]),
        asked: &Asked,
        outside: &mut Outside,
        hidden: &[Hidden<'_>],
        mut is_out: impl FnMut(u64, usize),
        work: &mut Work,
    ) -> Option<bool> {
        if outside.turn != self.walks.turn {
            return None;
        }
        let held = self.walks.parts(root).count();
        let labels = self.walks.labels.get(root);
        // Of each entry, whether a header is noted as outside of a part around.
        let is_noted = |entry: &Hidden<'_>, around: &[bool]| {
            let kept = entry.kept;
            let fork = self.engine.fork_point(&kept.chain);
            self.walks
                .parts(root)
                .zip(around)
                .filter(|(_, is_around)| **is_around)
                .any(|((_, extent), _)| {
                    if fork.is_none_or(|fork| kept.number < fork) {
                        extent.outside.run_end(&kept.chain, kept.number).is_some()
                    } else {
                        extent.outside.has_id(&kept.id)
                    }
                })
        };
        let label_of = |entry: &Hidden<'_>| {
            let fork = self.engine.fork_point(&entry.kept.chain);
            labels.and_then(|labels| labels.label(entry.kept, fork))
        };
        let is_entity = |entry: &Hidden<'_>, entity: &EntityRef| {
            if entry.was_full {
                is_change_of(entry.kept, entity)
            } else {
                label_of(entry)
                    .is_some_and(|label| label.0.is_some_and(|placing| placing.entity == *entity))
            }
        };
        let is_labeled = |entry: &Hidden<'_>| label_of(entry).is_some();
        loop {
            let some = outside.pass.some(body, work);
            if some.is_empty() {
                return Some(true);
            }
            work.spend(some.len().saturating_mul(hidden.len().saturating_add(held)) / FEW);
            for (place, what) in &some {
                if !asked.has(*place) {
                    continue;
                }
                match what {
                    What::Part(Part::Under(_) | Part::These(_)) => {}
                    What::Part(Part::Mine) => {
                        for (at, entry) in hidden.iter().enumerate() {
                            // NOTE(ts): it is not for the asker, or it would
                            // have been given. Of a header nobody but the
                            // asker's own principal can tell, so that stays
                            // open.
                            if entry.was_full && !self.may_be_about(entry.kept) {
                                is_out(*place, at);
                            }
                        }
                    }
                    What::Part(part) => {
                        let around: Vec<_> = self
                            .walks
                            .parts(root)
                            .map(|(held, _)| part.is_within(held))
                            .collect();
                        let entity = entity_of(part);
                        for (at, entry) in hidden.iter().enumerate() {
                            let is_so = if entry.was_full {
                                !is_in(entry.kept, what)
                            } else {
                                is_noted(entry, &around)
                                    || entity.as_ref().is_some_and(|entity| {
                                        is_labeled(entry) && !is_entity(entry, entity)
                                    })
                            };
                            if is_so {
                                is_out(*place, at);
                            }
                        }
                    }
                    What::These(count) => {
                        outside.around = self.around_these(root, *count);
                        outside.hits = vec![false; hidden.len()];
                    }
                    What::Entity(entity) => {
                        for (entry, hit) in hidden.iter().zip(&mut outside.hits) {
                            *hit = *hit || is_entity(entry, entity);
                        }
                        self.narrow(root, &mut outside.around, entity);
                    }
                    What::End => {
                        for ((at, entry), hit) in hidden.iter().enumerate().zip(&outside.hits) {
                            let is_known = entry.was_full || is_labeled(entry);
                            if is_known && !hit
                                || !entry.was_full && is_noted(entry, &outside.around)
                            {
                                is_out(*place, at);
                            }
                        }
                    }
                }
            }
            if work.is_over() {
                return Some(false);
            }
        }
    }
}
