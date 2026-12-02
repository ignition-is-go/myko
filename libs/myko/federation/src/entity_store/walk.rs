//! Which held entries a walk sends to a node that already has part of it.
//!
//! A walk's members are its start, every entity followed edges currently
//! lead to from it, and every edge of a followed type leading from one of
//! those entities, removed edges included.

use std::collections::{HashMap, HashSet};

use myko_items::walk::Walk;

use super::{Adjacency, ChangeKind, EntityStore, EntryHeader};
use crate::{
    LogPosition,
    entry::{EdgeRef, EntityRef, EntryId, Subject, TypeName},
};

/// One entry of the journal's tail, named without its value.
#[derive(Debug, Clone, Copy)]
pub struct TailEntry<'a> {
    pub position: LogPosition,
    pub id: EntryId,
    pub subject: &'a Subject,
}

/// The entities each exported walk currently reaches.
///
/// Kept per walk so an export asks "is this a member" without walking the
/// graph: one entity reference per member, per tracked walk.
#[derive(Default)]
pub(super) struct TrackedWalks(HashMap<Walk, Members>);

enum Members {
    Current(HashSet<EntityRef>),
    /// A followed edge inside the walk was removed. What it led to may still
    /// be reached another way, which only walking again from the start tells.
    Stale,
}

impl TrackedWalks {
    /// Extends every walk that follows a newly standing edge from a member.
    pub(super) fn joined(&mut self, edge: &EdgeRef, out: &Adjacency) {
        for (walk, members) in &mut self.0 {
            if let Members::Current(members) = members
                && walk.follows(&edge.ty)
                && members.contains(&edge.from)
            {
                reach(walk, out, &edge.to, members);
            }
        }
    }

    /// Marks every walk that followed a now removed edge between members.
    pub(super) fn parted(&mut self, edge: &EdgeRef) {
        for (walk, members) in &mut self.0 {
            if let Members::Current(current) = members
                && walk.follows(&edge.ty)
                && current.contains(&edge.from)
                && current.contains(&edge.to)
            {
                *members = Members::Stale;
            }
        }
    }
}

/// The edges at `near` of the types a walk follows, as the far entities.
fn followed<'a>(
    walk: &'a Walk,
    adjacency: &'a Adjacency,
    near: &EntityRef,
) -> impl Iterator<Item = (&'a TypeName, &'a EntityRef)> {
    adjacency
        .get(near)
        .into_iter()
        .flatten()
        .filter(|(edge, _)| walk.follows(edge))
        .flat_map(|(edge, far)| far.iter().map(move |far| (edge, far)))
}

/// Adds `from` and everything followed edges lead to from it.
fn reach(walk: &Walk, out: &Adjacency, from: &EntityRef, reached: &mut HashSet<EntityRef>) {
    let mut pending = vec![from];
    while let Some(entity) = pending.pop() {
        if reached.insert(entity.clone()) {
            pending.extend(
                followed(walk, out, entity)
                    .map(|(_, far)| far)
                    .filter(|far| !reached.contains(*far)),
            );
        }
    }
}

fn edge_subject(ty: &TypeName, from: &EntityRef, to: &EntityRef) -> Subject {
    Subject::Edge(EdgeRef {
        ty: ty.clone(),
        from: from.clone(),
        to: to.clone(),
    })
}

impl EntityStore {
    /// Returns the headers of the entries a walk sends to a node whose last
    /// batch from this store ended at `after`. `tail` names every entry this
    /// store journaled after that position, in journal order.
    ///
    /// # What the cursor promises
    ///
    /// Write `M(p)` for the walk's members when this journal ended at `p`. A
    /// node holding a cursor `c` holds every entry journaled at or before `c`
    /// about every subject in `M(c)`. This plan, read whole and applied,
    /// makes that true of the journal's current end `t`, so `t` is the next
    /// cursor. It is true of nothing in between: membership is read once, at
    /// `t`, so a batch may never end earlier than the store it was read from.
    ///
    /// # Why nothing is missed
    ///
    /// A subject in `M(t)` and in `M(c)` needs only its entries after `c`,
    /// and those are in the tail. A subject in `M(t)` and not in `M(c)` needs
    /// every entry, and is found from the tail alone: some edge on its path
    /// from the start did not stand at `c` and stands now, so the entry that
    /// now decides that edge was journaled after `c`. Every entity such an
    /// edge leads to, directly or onward, is a candidate. A candidate is let
    /// off only on proof it was in `M(c)`: it is the start, or an edge that
    /// stood at `c` leads to it from a member that is not a candidate or from
    /// a candidate already let off. Whether an edge stood at `c` is read from
    /// its held headers at or before `c`, never from an entry's arrival
    /// order, because a later arrival may rank below what was already held.
    ///
    /// # What an edge removal does
    ///
    /// The edge is a member through the entity it leads from, so its removal
    /// is sent. What it led to stops being a member unless something else
    /// still reaches it: nothing more about it is sent, including a removal
    /// of it written by the same command, and the receiver keeps what it has.
    pub(crate) fn plan_walk(
        &mut self,
        walk: &Walk,
        after: Option<LogPosition>,
        tail: &[TailEntry<'_>],
    ) -> Vec<(Subject, EntryHeader)> {
        self.track(walk);
        let Some(Members::Current(members)) = self.walks.0.get(walk) else {
            return Vec::new();
        };
        let Some(after) = after else {
            return self.histories(walk, members);
        };
        let newly = self.newly_reached(walk, members, after, tail);
        let mut sent = self.histories(walk, &newly);
        for entry in tail {
            let entity = match entry.subject {
                Subject::Entity(entity) => entity,
                Subject::Edge(edge) if walk.follows(&edge.ty) => &edge.from,
                Subject::Edge(_) => continue,
            };
            if members.contains(entity)
                && !newly.contains(entity)
                && let Some(header) = self.header(entry)
            {
                sent.push((entry.subject.clone(), *header));
            }
        }
        sent
    }

    /// Returns the members that were not members at `after`, and possibly
    /// some that were: sending a whole history twice is harmless, missing one
    /// is not.
    fn newly_reached(
        &self,
        walk: &Walk,
        members: &HashSet<EntityRef>,
        after: LogPosition,
        tail: &[TailEntry<'_>],
    ) -> HashSet<EntityRef> {
        let mut judged = HashSet::new();
        let mut candidates = HashSet::new();
        for entry in tail {
            if let Subject::Edge(edge) = entry.subject
                && walk.follows(&edge.ty)
                && members.contains(&edge.from)
                && judged.insert(edge)
                && self.stands(entry.subject)
                && !self.stood_at(entry.subject, after)
            {
                reach(walk, &self.out, &edge.to, &mut candidates);
            }
        }

        let mut pending = candidates
            .iter()
            .filter(|candidate| {
                *candidate == &walk.start
                    || followed(walk, &self.into, candidate).any(|(edge, parent)| {
                        members.contains(parent)
                            && !candidates.contains(parent)
                            && self.stood_at(&edge_subject(edge, parent, candidate), after)
                    })
            })
            .collect::<Vec<_>>();
        let mut let_off = HashSet::new();
        while let Some(entity) = pending.pop() {
            if let_off.insert(entity) {
                pending.extend(
                    followed(walk, &self.out, entity)
                        .filter(|(edge, far)| {
                            candidates.contains(*far)
                                && !let_off.contains(*far)
                                && self.stood_at(&edge_subject(edge, entity, far), after)
                        })
                        .map(|(_, far)| far),
                );
            }
        }
        candidates
            .iter()
            .filter(|candidate| !let_off.contains(*candidate))
            .cloned()
            .collect()
    }

    /// Returns every held header about each entity and about every edge of a
    /// followed type leading from it, removed edges included.
    fn histories<'a>(
        &self,
        walk: &Walk,
        entities: impl IntoIterator<Item = &'a EntityRef>,
    ) -> Vec<(Subject, EntryHeader)> {
        let mut sent = Vec::new();
        let mut whole = |subject: Subject| {
            for header in self.history(&subject) {
                sent.push((subject.clone(), *header));
            }
        };
        for entity in entities {
            for (edge, far) in followed(walk, &self.ever, entity) {
                whole(edge_subject(edge, entity, far));
            }
            whole(Subject::Entity(entity.clone()));
        }
        sent
    }

    fn header(&self, entry: &TailEntry<'_>) -> Option<&EntryHeader> {
        let history = self.history(entry.subject);
        let first = history.partition_point(|header| header.position < entry.position);
        history
            .get(first..)?
            .iter()
            .take_while(|header| header.position == entry.position)
            .find(|header| header.id == entry.id)
    }

    fn stands(&self, edge: &Subject) -> bool {
        self.current
            .get(edge)
            .is_some_and(|entry| ChangeKind::from(&entry.change) == ChangeKind::Set)
    }

    /// Returns whether an edge was set when this journal ended at `at`.
    fn stood_at(&self, edge: &Subject, at: LogPosition) -> bool {
        let history = self.history(edge);
        let held = history.partition_point(|header| header.position <= at);
        if held == history.len() {
            return self.stands(edge);
        }
        history
            .iter()
            .take(held)
            .max_by_key(|header| (header.height, header.id))
            .is_some_and(|header| header.kind == ChangeKind::Set)
    }

    fn track(&mut self, walk: &Walk) {
        if matches!(self.walks.0.get(walk), Some(Members::Current(_))) {
            return;
        }
        let mut members = HashSet::new();
        reach(walk, &self.out, &walk.start, &mut members);
        self.walks.0.insert(walk.clone(), Members::Current(members));
    }

    /// Returns the entities a walk currently reaches, its start included.
    ///
    /// The walk is tracked from the first call: each later edge change costs
    /// one check per tracked walk, and the store keeps one entity reference
    /// per member until [`Self::forget_walk`].
    pub fn walk_members(&mut self, walk: &Walk) -> impl Iterator<Item = &EntityRef> {
        self.track(walk);
        match self.walks.0.get(walk) {
            Some(Members::Current(members)) => Some(members.iter()),
            Some(Members::Stale) | None => None,
        }
        .into_iter()
        .flatten()
    }

    /// Whether a walk reaches `entity` now, read from the edges alone, so a
    /// single question tracks nothing.
    #[must_use]
    pub fn reaches(&self, walk: &Walk, entity: &EntityRef) -> bool {
        let mut seen = HashSet::new();
        let mut pending = vec![&walk.start];
        while let Some(near) = pending.pop() {
            if near == entity {
                return true;
            }
            if seen.insert(near) {
                pending.extend(followed(walk, &self.out, near).map(|(_, far)| far));
            }
        }
        false
    }

    /// Stops tracking a walk nothing exports any more.
    pub fn forget_walk(&mut self, walk: &Walk) {
        self.walks.0.remove(walk);
    }
}
