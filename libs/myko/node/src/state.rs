//! State by field, from the entries each change had seen.
//!
//! The rule. A change sets or deletes fields of one subject, or removes the
//! subject, and names for each the entries its writer had seen. A change that
//! names another for a field replaces it in that field. A removal that names
//! an entry replaces it in every field. What no accepted change replaces is
//! current. Two current entries are a collision for a person to settle, never
//! a silent win. A later change that names every entry of a collision settles
//! it.
//!
//! A collision is one list of alternates. An alternate is a value or an
//! absence. The list is ordered by the height each writer stated, then by
//! entry id, the greatest pair first, and its first member is displayed. The
//! order decides what is displayed and never whether a collision exists.
//!
//! A field that the owner's voters decided belongs to them. Of the strict
//! changes and removals that touch it, the one with the highest version of the
//! record is current. What it names and its heights decide nothing, and no
//! relaxed change takes part there, whatever it names and whenever it was
//! written.
//!
//! State is a function of the set of accepted entries and of nothing else:
//! the arrival order, the clock and the entries' numbers play no part. A name
//! of an entry the node does not hold is kept, so the entry is replaced when
//! it arrives.
//!
//! A node that holds an entry as a header alone does not know which subject
//! it changed. So the state of a subject is exact only on a node that holds
//! every change of that subject in full.
//!
//! A type's version is not part of what a subject is. A change says at which
//! major it was written, and a read says at which level the root is. A change
//! above the level is kept and takes no part: it shows no value and replaces
//! nothing. So a migration's values become current at one moment, when the
//! level rises, and nothing is written then. A change in an older shape
//! replaces nothing in a newer one. What a migration wrote for a major that
//! was never the level takes no part at any level above it.
//!
//! The index lives in the node and is rebuilt from the journal at open. It
//! keeps, beside every write, the ones that can still be current at some
//! level. A read looks at those alone, so it costs the same however often a
//! field was written.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    ActsBy, ChainId, Content, Delivery, Edit, EntityRef, EntryId, Height, Opened, RecordVersion,
    Root, Seen, Sequence, Subject, TypeName,
};
use myko_journal::{Record, Shelf};

use crate::{
    level::{At, Rewrite},
    standing::Standing,
    verdict::Verdict,
};

/// What a node shows for one field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// The node holds no accepted change of the subject at or below the
    /// root's level.
    Unknown,
    /// The field was never set, or was deleted, or its subject removed.
    Absent,
    Value(Vec<u8>),
    /// Concurrent changes that do not agree, the greatest height first, then
    /// the greatest entry id. The first is the one displayed. Every node that
    /// holds them picks it the same way.
    Collision(Vec<Alternate>),
    /// One value, as it was written at a major below the root's level. It is
    /// for this build's reader to read, not for a reader of the level.
    Older {
        value: Vec<u8>,
        major: u32,
    },
    /// The root's level for the type's package is above what this build
    /// reads. The node keeps every entry and shows none of the values.
    NeedsNewer {
        reads: Option<u32>,
        level: u32,
    },
    /// The node's journal failed, so the node answers nothing until it is
    /// opened again.
    Stopped,
}

/// One member of a collision.
///
/// Alternates compare by value first, so a sorted list of them reads as a set
/// of values. That is not the order of a collision.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Alternate {
    /// `None` is an absence: the field was deleted or its subject removed.
    pub value: Option<Vec<u8>>,
    /// The height its writer stated.
    pub height: Height,
    /// The entry that made the change. When several agree, the one that
    /// comes first in the collision's order.
    pub entry: EntryId,
    /// The major it was written at. The value is in that major's shape.
    pub major: u32,
}

/// Whether the alternate is this value, whoever wrote it.
impl PartialEq<Vec<u8>> for Alternate {
    fn eq(&self, value: &Vec<u8>) -> bool {
        self.value.as_ref() == Some(value)
    }
}

/// Where a name replaces the entry it names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    // NOTE(ts): shared, since one change may name many entries in a field
    // whose name is long.
    Field(Arc<str>),
    Subject,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SubjectKey {
    root: Root,
    ty: TypeName,
    subject: Subject,
}

impl SubjectKey {
    fn plain(&self) -> PlainType {
        (Arc::clone(&self.ty.package), Arc::clone(&self.ty.name))
    }

    /// The subject whatever major a change names it at. An edge names its
    /// ends with their types, so their majors are left out too.
    fn new(root: Root, ty: &TypeName, subject: &Subject) -> Self {
        let plain = |ty: &TypeName| TypeName {
            major: 0,
            ..ty.clone()
        };
        let end = |end: &EntityRef| EntityRef {
            ty: plain(&end.ty),
            id: end.id.clone(),
        };
        Self {
            root,
            ty: plain(ty),
            subject: match subject {
                Subject::Entity(_) => subject.clone(),
                Subject::Edge { from, to } => Subject::Edge {
                    from: end(from),
                    to: end(to),
                },
            },
        }
    }
}

/// One write of one field, or one removal, as its writer stated it.
#[derive(Debug, Clone)]
struct Write {
    /// `None` deletes the field or removes the subject.
    value: Option<Vec<u8>>,
    height: Height,
    major: u32,
    /// Whether a migration wrote it.
    migrated: bool,
    /// The version of the record that the owner's voters decided it as.
    /// `None` for a relaxed write.
    decided: Option<RecordVersion>,
}

/// One naming of an entry: where, by whom, at which major, and whether a
/// migration did it.
type Naming = (Scope, EntryId, u32, bool);

#[derive(Debug, Default, Clone)]
struct FieldState {
    writes: BTreeMap<EntryId, Write>,
    /// The writes that no change replaces at every level.
    standing: BTreeSet<EntryId>,
}

#[derive(Debug, Default, Clone)]
struct SubjectState {
    fields: BTreeMap<Arc<str>, FieldState>,
    removals: BTreeMap<EntryId, Write>,
    /// The removals that no change replaces in every field at every level.
    standing: BTreeSet<EntryId>,
    named: BTreeMap<EntryId, BTreeSet<Naming>>,
}

impl SubjectState {
    /// Whether some change replaces `entry` in `field` at every level where
    /// `entry`, stated as `write`, takes part. One written at the same major
    /// does, unless only it needs its major to have been published. `None`
    /// asks for one that does in every field.
    ///
    /// The change that replaces it takes part wherever `entry` does, so what
    /// this leaves out of the standing sets is never current.
    ///
    /// No name replaces what the voters decided. A later version does.
    fn settled(&self, entry: &EntryId, write: &Write, field: Option<&str>) -> bool {
        if write.decided.is_some() {
            return field
                .into_iter()
                .flat_map(|field| self.writes(field))
                .chain(self.removed())
                .any(|(_, by)| {
                    by.decided > write.decided
                        && by.major == write.major
                        && (!by.migrated || write.migrated)
                });
        }
        self.named.get(entry).is_some_and(|names| {
            names.iter().any(|(scope, _, by, migrated)| {
                *by == write.major
                    && (!migrated || write.migrated)
                    && match scope {
                        Scope::Subject => true,
                        Scope::Field(named) => field.is_some_and(|field| &**named == field),
                    }
            })
        })
    }

    /// Brings the standing sets in line for `entry` where `scope` reaches.
    /// `fields` are the fields `entry` wrote.
    fn settle(&mut self, entry: &EntryId, scope: &Scope, fields: &[Arc<str>]) {
        let fields = match scope {
            Scope::Field(field) => std::slice::from_ref(field),
            Scope::Subject => fields,
        };
        for field in fields {
            let stands = self
                .fields
                .get(field)
                .and_then(|held| held.writes.get(entry))
                .is_some_and(|write| !self.settled(entry, write, Some(field)));
            if let Some(held) = self.fields.get_mut(field) {
                if stands {
                    held.standing.insert(*entry);
                } else {
                    held.standing.remove(entry);
                }
            }
        }
        if *scope == Scope::Subject {
            let stands = self
                .removals
                .get(entry)
                .is_some_and(|removal| !self.settled(entry, removal, None));
            if stands {
                self.standing.insert(*entry);
            } else {
                self.standing.remove(entry);
            }
        }
    }

    /// Brings the standing sets in line for what the voters decided, once one
    /// of their versions came or left. It wrote `fields`, or removed the
    /// subject.
    ///
    /// One that came can settle only what stands. One that left may have been
    /// all that settled an older one, so `left` looks at every version. The
    /// newest goes first, so that each finds the one that settles it.
    fn settle_decided(&mut self, fields: &[Arc<str>], removal: bool, left: bool) {
        let mut versions = Vec::new();
        let mut look = |scope: Scope, writes: &BTreeMap<_, Write>, standing: &BTreeSet<EntryId>| {
            let mut add = |id: &EntryId, write: &Write| {
                if write.decided.is_some() {
                    versions.push((write.decided, scope.clone(), *id));
                }
            };
            if left {
                for (id, write) in writes {
                    add(id, write);
                }
            } else {
                standing
                    .iter()
                    .filter_map(|id| writes.get(id).map(|write| (id, write)))
                    .for_each(|(id, write)| add(id, write));
            }
        };
        if removal {
            look(Scope::Subject, &self.removals, &self.standing);
            for (field, held) in &self.fields {
                look(
                    Scope::Field(Arc::clone(field)),
                    &held.writes,
                    &held.standing,
                );
            }
        }
        for field in fields {
            if let Some(held) = self.fields.get(field) {
                look(
                    Scope::Field(Arc::clone(field)),
                    &held.writes,
                    &held.standing,
                );
            }
        }
        versions.sort_unstable_by(|one, other| other.cmp(one));
        for (_, scope, id) in versions {
            self.settle(&id, &scope, &[]);
        }
    }

    /// The standing writes of `field`.
    fn writes(&self, field: &str) -> impl Iterator<Item = (&EntryId, &Write)> {
        self.fields.get(field).into_iter().flat_map(|held| {
            held.standing
                .iter()
                .filter_map(|id| held.writes.get_key_value(id))
        })
    }

    /// The standing removals.
    fn removed(&self) -> impl Iterator<Item = (&EntryId, &Write)> {
        self.standing
            .iter()
            .filter_map(|id| self.removals.get_key_value(id))
    }

    /// Whether a change that takes part at `at` replaces `entry`, written at
    /// `major`, in `field`. `None` asks for one that does in every field.
    fn replaced(&self, entry: &EntryId, major: u32, field: Option<&str>, at: At<'_>) -> bool {
        self.named.get(entry).is_some_and(|names| {
            names.iter().any(|(scope, _, by, migrated)| {
                *by >= major
                    && at.takes(*by, *migrated)
                    && match scope {
                        Scope::Subject => true,
                        Scope::Field(named) => field.is_some_and(|field| &**named == field),
                    }
            })
        })
    }

    /// Whether any change of the subject takes part at `at`.
    fn is_known_at(&self, at: At<'_>) -> bool {
        self.fields
            .keys()
            .flat_map(|field| self.writes(field))
            .chain(self.removed())
            .any(|(_, write)| at.takes(write.major, write.migrated))
    }

    /// The newest version at which the owner's voters decided `field`.
    fn decided(&self, field: &str, at: At<'_>) -> Option<RecordVersion> {
        self.writes(field)
            .chain(self.removed())
            .filter(|(_, write)| at.takes(write.major, write.migrated))
            .filter_map(|(_, write)| write.decided)
            .max()
    }

    /// Every write and removal that takes part at `at` and that no other one
    /// replaces in `field`, in a collision's order. Once the voters decided
    /// the field, only the newest version they decided does.
    fn current(&self, field: &str, at: At<'_>) -> Vec<Alternate> {
        let decided = self.decided(field, at);
        let mut current: Vec<_> = self
            .writes(field)
            .chain(self.removed())
            .filter(|(id, write)| {
                at.takes(write.major, write.migrated)
                    && match decided {
                        Some(_) => write.decided == decided,
                        None => !self.replaced(id, write.major, Some(field), at),
                    }
            })
            .map(|(id, write)| Alternate {
                value: write.value.clone(),
                height: write.height,
                entry: *id,
                major: write.major,
            })
            .collect();
        current.sort_by_key(|alternate| Reverse((alternate.height, alternate.entry)));
        current
    }

    fn shown(&self, field: &str, at: At<'_>) -> Shown {
        let mut alternates: Vec<Alternate> = Vec::new();
        for alternate in self.current(field, at) {
            // NOTE(ts): equal concurrent values agree, and so do two
            // absences, so there is nothing for a person to settle. Equal
            // bytes in two shapes may mean two things, so they do not agree.
            if !alternates.iter().any(|listed| {
                listed.value == alternate.value
                    && (listed.value.is_none() || listed.major == alternate.major)
            }) {
                alternates.push(alternate);
            }
        }
        if alternates.len() > 1 {
            return Shown::Collision(alternates);
        }
        match alternates.pop() {
            Some(Alternate {
                value: Some(value),
                major,
                ..
            }) => {
                if major < at.level {
                    Shown::Older { value, major }
                } else {
                    Shown::Value(value)
                }
            }
            _ => Shown::Absent,
        }
    }

    fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.removals.is_empty()
    }
}

/// What one accepted entry contributed, so it can be taken back if the
/// entry leaves the accepted shelf.
#[derive(Debug, Clone)]
struct Contribution {
    key: SubjectKey,
    fields: Vec<Arc<str>>,
    removal: bool,
    names: Vec<(EntryId, Scope)>,
    major: u32,
    migrated: bool,
    /// Whether the owner's voters decided it.
    decided: bool,
    wrote: Wrote,
    at: (ChainId, Sequence),
}

/// On whose word a node wrote an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrote {
    /// It is on the list of the root's owner, and wrote for the owner.
    ForOwner,
    /// A grant lets it.
    ByGrant,
}

impl Contribution {
    /// The entries it names in `field`.
    fn names_in<'a>(&'a self, field: &'a str) -> impl Iterator<Item = EntryId> + 'a {
        self.names
            .iter()
            .filter(move |(_, scope)| matches!(scope, Scope::Field(named) if &**named == field))
            .map(|(named, _)| *named)
    }
}

/// The package and the name of a type, whatever its major.
pub type PlainType = (Arc<str>, Arc<str>);

/// What a program knows of the forms of values that their majors do not say.
/// Two builds can give one major two forms until a release has it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Forms {
    /// The subjects that no migration writes again. Their values stay at the
    /// major they were written at, also when the level rises past it.
    pub left: BTreeMap<PlainType, BTreeSet<Subject>>,
    /// The number from which on the node's own chain has migrated values in
    /// the form that this program gives them. One before it is of a migration
    /// that stopped, and is written again.
    pub migrated_from: BTreeMap<PlainType, Sequence>,
}

/// Who changed a subject.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Changed {
    /// The newest change that the node itself wrote at or below the major it
    /// was asked for: its number and its major.
    pub own: Option<(Sequence, u32)>,
    /// Whether another node wrote one.
    pub has_others: bool,
}

/// Whose changes the values are from that a subject shows. A value that a
/// migration wrote is from the changes it was made from.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Sources {
    /// The oldest change of the node itself.
    pub own: Option<Sequence>,
    /// The majors of those of other nodes.
    pub others: BTreeSet<u32>,
}

/// Entries in the order of their places.
type InOrder = BTreeSet<((ChainId, Sequence), EntryId)>;

/// The merged state of every subject a node holds accepted changes of.
#[derive(Debug, Default, Clone)]
pub struct State {
    subjects: BTreeMap<SubjectKey, SubjectState>,
    by_entry: BTreeMap<EntryId, Contribution>,
    /// What migrations wrote, by the root, the package and the major, each in
    /// the order of its chain.
    migrated: BTreeMap<(Root, Arc<str>, u32), InOrder>,
    /// The major of each permitted change that this node holds with its
    /// content and that does not stand. It takes no part in what is shown. A migration
    /// reads it, to tell a source that was set aside from one not held.
    set_aside: BTreeMap<EntryId, u32>,
    /// The entities whose accepted changes are not what they were when
    /// [`State::take_touched`] was last called.
    touched: BTreeSet<(Root, EntityRef)>,
}

impl State {
    /// Takes `record` into the state when it is an accepted change with its
    /// content, and takes it out otherwise. Running it twice changes nothing.
    pub fn index(&mut self, root: Root, record: &Record, standing: &Standing) {
        let id = record.header().id();
        self.forget(&id);
        // NOTE(ts): a refused change is held as its header would be, so it
        // is no source that was set aside.
        if !standing.is_permitted() {
            return;
        }
        let Delivery::Full(entry) = record.delivery() else {
            return;
        };
        let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
            return;
        };
        let major = change.ty.major;
        let decided = change.authority.decision().map(|decision| decision.record);
        // NOTE(ts): the voters made a decision, whatever became of the chain
        // or the statement of the node that carries it.
        if decided.is_none() && standing.shelf() == Shelf::Held {
            self.set_aside.insert(id, major);
            return;
        }
        let key = SubjectKey::new(root, &change.ty, &change.subject);
        let migrated = change.migration(&root).is_some();
        self.touch(&key);
        let state = self.subjects.entry(key.clone()).or_default();
        let mut contribution = Contribution {
            key,
            fields: Vec::new(),
            removal: false,
            names: Vec::new(),
            major,
            migrated,
            decided: decided.is_some(),
            wrote: match change.by {
                ActsBy::Designation(_) => Wrote::ForOwner,
                ActsBy::Statement(_) | ActsBy::Grant { .. } => Wrote::ByGrant,
            },
            at: (record.header().chain(), record.number()),
        };
        let mut name = |seen: &Seen, scope: Scope, state: &mut SubjectState| {
            for named in seen.entries() {
                state
                    .named
                    .entry(*named)
                    .or_default()
                    .insert((scope.clone(), id, major, migrated));
                contribution.names.push((*named, scope.clone()));
            }
        };
        match &change.edit {
            Edit::Fields(edits) => {
                for edit in edits.edits() {
                    let field = Arc::clone(&edit.field);
                    let held = state.fields.entry(Arc::clone(&field)).or_default();
                    held.writes.insert(
                        id,
                        Write {
                            value: edit.value.as_ref().map(|value| value.as_bytes().to_vec()),
                            height: edit.seen.height(),
                            major,
                            migrated,
                            decided,
                        },
                    );
                    name(&edit.seen, Scope::Field(Arc::clone(&field)), state);
                    contribution.fields.push(field);
                }
            }
            Edit::Remove(seen) => {
                state.removals.insert(
                    id,
                    Write {
                        value: None,
                        height: seen.height(),
                        major,
                        migrated,
                        decided,
                    },
                );
                name(seen, Scope::Subject, state);
                contribution.removal = true;
            }
        }
        for (named, scope) in &contribution.names {
            state.settle(
                named,
                scope,
                wrote(&self.by_entry, named, &contribution.key),
            );
        }
        state.settle(&id, &Scope::Subject, &contribution.fields);
        if contribution.decided {
            state.settle_decided(&contribution.fields, contribution.removal, false);
        }
        if migrated {
            let of = (root, Arc::clone(&contribution.key.ty.package), major);
            let written = self.migrated.entry(of).or_default();
            written.insert((contribution.at, id));
        }
        self.by_entry.insert(id, contribution);
    }

    fn touch(&mut self, key: &SubjectKey) {
        if let Subject::Entity(id) = &key.subject {
            self.touched.insert((
                key.root,
                EntityRef {
                    ty: key.ty.clone(),
                    id: id.clone(),
                },
            ));
        }
    }

    /// The entities that changed since this was last called.
    pub fn take_touched(&mut self) -> BTreeSet<(Root, EntityRef)> {
        std::mem::take(&mut self.touched)
    }

    /// Whether a subject has a value in any field at `at`.
    pub fn is_live(&self, root: Root, ty: &TypeName, subject: &Subject, at: At<'_>) -> bool {
        self.subjects
            .get(&SubjectKey::new(root, ty, subject))
            .is_some_and(|state| {
                state.fields.keys().any(|field| {
                    state
                        .current(field, at)
                        .iter()
                        .any(|alternate| alternate.value.is_some())
                })
            })
    }

    /// Whether a field of a subject has a value at `at` that the owner's
    /// voters decided. No relaxed removal takes it away.
    pub fn has_decided(&self, root: Root, ty: &TypeName, subject: &Subject, at: At<'_>) -> bool {
        self.subjects
            .get(&SubjectKey::new(root, ty, subject))
            .is_some_and(|state| {
                state.fields.keys().any(|field| {
                    state.decided(field, at).is_some()
                        && state
                            .current(field, at)
                            .iter()
                            .any(|alternate| alternate.value.is_some())
                })
            })
    }

    /// Whether a removal of the subject takes part at `at` and nothing was
    /// set after it.
    pub fn is_removed(&self, root: Root, ty: &TypeName, subject: &Subject, at: At<'_>) -> bool {
        !self.is_live(root, ty, subject, at)
            && self
                .subjects
                .get(&SubjectKey::new(root, ty, subject))
                .is_some_and(|state| {
                    state
                        .removals
                        .values()
                        .any(|removal| at.takes(removal.major, removal.migrated))
                })
    }

    /// Takes out what the entry `id` contributed, when it did.
    pub fn forget(&mut self, id: &EntryId) {
        self.set_aside.remove(id);
        let Some(contribution) = self.by_entry.remove(id) else {
            return;
        };
        if contribution.migrated {
            let Contribution { key, major, at, .. } = &contribution;
            let of = (key.root, Arc::clone(&key.ty.package), *major);
            if let Some(written) = self.migrated.get_mut(&of) {
                written.remove(&(*at, *id));
                if written.is_empty() {
                    self.migrated.remove(&of);
                }
            }
        }
        self.touch(&contribution.key);
        let Some(state) = self.subjects.get_mut(&contribution.key) else {
            return;
        };
        for field in &contribution.fields {
            if let Some(held) = state.fields.get_mut(field) {
                held.writes.remove(id);
                held.standing.remove(id);
                if held.writes.is_empty() {
                    state.fields.remove(field);
                }
            }
        }
        if contribution.removal {
            state.removals.remove(id);
            state.standing.remove(id);
        }
        for (named, scope) in contribution.names {
            let name = (scope, *id, contribution.major, contribution.migrated);
            if let Some(names) = state.named.get_mut(&named) {
                names.remove(&name);
                if names.is_empty() {
                    state.named.remove(&named);
                }
            }
            let fields = wrote(&self.by_entry, &named, &contribution.key);
            state.settle(&named, &name.0, fields);
        }
        if contribution.decided {
            state.settle_decided(&contribution.fields, contribution.removal, true);
        }
        if state.is_empty() && state.named.is_empty() {
            self.subjects.remove(&contribution.key);
        }
    }

    /// The height a writer states for `field`, or for a removal when there is
    /// none: one more than the greatest height among the entries it names.
    /// Deletes and removals count. A named entry this node does not hold in
    /// full, or that did not touch the field, has no height here.
    pub fn height_above(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        field: Option<&str>,
        named: &Seen,
    ) -> Height {
        let Some(state) = self.subjects.get(&SubjectKey::new(root, ty, subject)) else {
            return Height::FIRST;
        };
        Height::above(named.entries().iter().flat_map(|id| {
            state
                .fields
                .iter()
                .filter(move |(name, _)| field.is_none_or(|field| &***name == field))
                .map(|(_, held)| &held.writes)
                .chain([&state.removals])
                .filter_map(move |writes| writes.get(id).map(|write| write.height))
        }))
    }

    /// The current entries of one field at `at`, in a collision's order.
    /// `None` when no change of the subject takes part there.
    pub fn current(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        field: &str,
        at: At<'_>,
    ) -> Option<Vec<Alternate>> {
        self.known(root, ty, subject, at)
            .map(|state| state.current(field, at))
    }

    /// What a removal of the subject names: every entry current in any
    /// field, and every removal no change replaces in every field.
    pub fn seen_by_removal(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        at: At<'_>,
    ) -> Seen {
        let Some(state) = self.subjects.get(&SubjectKey::new(root, ty, subject)) else {
            return Seen::default();
        };
        let mut seen = Vec::new();
        for field in state.fields.keys() {
            seen.extend(
                state
                    .current(field, at)
                    .into_iter()
                    .map(|alternate| alternate.entry),
            );
        }
        // NOTE(ts): a removal replaced in one field still stands in the
        // fields no change set after it.
        seen.extend(
            state
                .removed()
                .filter(|(id, removal)| {
                    at.takes(removal.major, removal.migrated)
                        && !state.replaced(id, removal.major, None, at)
                })
                .map(|(id, _)| *id),
        );
        Seen::new(seen)
    }

    pub fn shown(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        field: &str,
        at: At<'_>,
    ) -> Shown {
        self.known(root, ty, subject, at)
            .map_or(Shown::Unknown, |state| state.shown(field, at))
    }

    /// The subject's state, when a change of it takes part at `at`.
    fn known(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        at: At<'_>,
    ) -> Option<&SubjectState> {
        self.subjects
            .get(&SubjectKey::new(root, ty, subject))
            .filter(|state| state.is_known_at(at))
    }

    /// Every field any accepted change of the subject set or deleted, in
    /// order, with what the node shows for it at `at`.
    pub fn fields(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        at: At<'_>,
    ) -> impl Iterator<Item = (&str, Shown)> {
        self.known(root, ty, subject, at)
            .into_iter()
            .flat_map(move |state| {
                state
                    .fields
                    .keys()
                    .map(move |field| (&**field, state.shown(field, at)))
            })
    }

    /// The newest major at which a change removed the subject.
    pub fn removed_at(&self, root: Root, ty: &TypeName, subject: &Subject) -> Option<u32> {
        self.subjects
            .get(&SubjectKey::new(root, ty, subject))?
            .removals
            .values()
            .map(|removal| removal.major)
            .max()
    }

    /// Every subject the node holds an accepted change of under `root`,
    /// removed ones included, ordered by type. The major in a type is 0.
    pub fn subjects(&self, root: Root) -> impl Iterator<Item = (&TypeName, &Subject)> {
        self.under(root, "")
            .filter(|(_, state)| !state.is_empty())
            .map(|(key, _)| (&key.ty, &key.subject))
    }

    /// The subjects under `root` in the order of their types, from those of
    /// `package` on. No package has a name before the empty one.
    fn under(
        &self,
        root: Root,
        package: &str,
    ) -> impl Iterator<Item = (&SubjectKey, &SubjectState)> {
        let first = SubjectKey {
            root,
            ty: TypeName::new(package, "", 0),
            subject: Subject::Entity("".into()),
        };
        self.subjects
            .range(first..)
            .take_while(move |(key, _)| key.root == root)
    }

    /// Every accepted change with its content.
    pub fn changes(&self) -> impl Iterator<Item = HeldChange<'_>> {
        self.by_entry.iter().map(|(entry, by)| HeldChange {
            entry: *entry,
            by,
            state: self,
        })
    }

    /// Who wrote the accepted changes of a subject up to the major in `ty`.
    /// Those that others replaced play no part.
    pub fn changed(&self, root: Root, ty: &TypeName, subject: &Subject, own: &ChainId) -> Changed {
        let mut changed = Changed::default();
        let Some(state) = self.subjects.get(&SubjectKey::new(root, ty, subject)) else {
            return changed;
        };
        let writes = state.fields.values().flat_map(|held| held.writes.keys());
        for by in writes
            .chain(state.removals.keys())
            .filter_map(|entry| self.by_entry.get(entry))
            .filter(|by| by.major <= ty.major)
        {
            if by.at.0 == *own {
                changed.own = changed.own.max(Some((by.at.1, by.major)));
            } else {
                changed.has_others = true;
            }
        }
        changed
    }

    /// Whose changes the values of a subject at `at` are from.
    pub fn sources(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        at: At<'_>,
        own: &ChainId,
    ) -> Sources {
        let mut sources = Sources::default();
        let Some(state) = self.known(root, ty, subject, at) else {
            return sources;
        };
        for field in state.fields.keys() {
            let shown = state.current(field, at).into_iter();
            let shown = shown.filter(|alternate| alternate.value.is_some());
            let left = shown.map(|alternate| alternate.entry).collect();
            self.trace(field, left, own, &mut sources);
        }
        sources
    }

    /// Whose changes the values of a subject were from that the newest removal
    /// of `own` took away.
    pub fn removed_sources(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        own: &ChainId,
    ) -> Sources {
        let mut sources = Sources::default();
        let Some(state) = self.subjects.get(&SubjectKey::new(root, ty, subject)) else {
            return sources;
        };
        let removals = state.removals.keys();
        let removals = removals.filter_map(|entry| self.by_entry.get(entry));
        let Some(removal) = removals
            .filter(|by| by.at.0 == *own)
            .max_by_key(|by| by.at.1)
        else {
            return sources;
        };
        for (field, held) in &state.fields {
            let named = removal.names.iter().map(|(named, _)| *named);
            let left = named
                .filter(|named| {
                    let write = held.writes.get(named);
                    write.is_some_and(|write| write.value.is_some())
                })
                .collect();
            self.trace(field, left, own, &mut sources);
        }
        sources
    }

    /// Adds to `sources` whose changes the entries `left` have their value of
    /// `field` from.
    fn trace(&self, field: &str, mut left: Vec<EntryId>, own: &ChainId, sources: &mut Sources) {
        let mut looked_at = BTreeSet::new();
        while let Some(entry) = left.pop() {
            let Some(by) = self.by_entry.get(&entry) else {
                continue;
            };
            if !looked_at.insert(entry) {
                continue;
            }
            if by.migrated {
                left.extend(by.names_in(field));
            } else if by.at.0 == *own {
                let oldest = sources.own.map_or(by.at.1, |oldest| oldest.min(by.at.1));
                sources.own = Some(oldest);
            } else {
                sources.others.insert(by.major);
            }
        }
    }

    /// The names of the fields this node holds of a subject.
    pub fn fields_of(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> impl Iterator<Item = &str> {
        self.subjects
            .get(&SubjectKey::new(root, ty, subject))
            .into_iter()
            .flat_map(|state| state.fields.keys().map(|field| &**field))
    }

    /// What the migration of `package` under `root` to `major` wrote, by chain
    /// and number.
    pub fn of_migration(&self, root: Root, package: &str, major: u32) -> Vec<EntryId> {
        let written = self.migrated.get(&(root, package.into(), major));
        written.into_iter().flatten().map(|(_, id)| *id).collect()
    }

    /// Every package and major under `root` that a migration wrote values at.
    pub fn migrations(&self, root: Root) -> BTreeSet<(std::sync::Arc<str>, u32)> {
        self.migrated
            .range((root, Arc::from(""), 0)..)
            .take_while(|((under, ..), _)| *under == root)
            .map(|((_, package, major), _)| (Arc::clone(package), *major))
            .collect()
    }

    /// What a migration of `package` from the level of `at` to `to` still has
    /// to write, for each subject.
    ///
    /// When nothing is left, each value current at the level has one migrated
    /// value that names it, and no migrated value is left of one that is no
    /// longer current. So a collision stays the collision it was.
    ///
    /// When `to` is the level itself, what is left is each value in an older
    /// shape in a field that has none in the shape of the level.
    ///
    /// What `forms` says stays as it is has nothing left, and a migrated value
    /// of `own` that it calls older than this program's form is outdated.
    pub fn unmigrated(
        &self,
        (root, package): (Root, &str),
        at: At<'_>,
        to: u32,
        (forms, own): (&Forms, &ChainId),
    ) -> Vec<(TypeName, Subject, Vec<Rewrite>)> {
        self.under(root, package)
            .take_while(|(key, _)| &*key.ty.package == package)
            .filter(|(key, _)| {
                let left = forms.left.get(&key.plain());
                left.is_none_or(|left| !left.contains(&key.subject))
            })
            .map(|(key, state)| {
                let from = forms.migrated_from.get(&key.plain());
                let from = from.map(|from| (own, *from));
                let rewrites = state
                    .fields
                    .keys()
                    .flat_map(|field| self.unmigrated_in(key, state, field, (at, to), from))
                    .collect::<Vec<_>>();
                (key.ty.clone(), key.subject.clone(), rewrites)
            })
            .filter(|(_, _, rewrites)| !rewrites.is_empty())
            .collect()
    }

    fn unmigrated_in(
        &self,
        key: &SubjectKey,
        state: &SubjectState,
        field: &str,
        (at, to): (At<'_>, u32),
        from: Option<(&ChainId, Sequence)>,
    ) -> Vec<Rewrite> {
        // NOTE(ts): only the voters replace what they decided. It is shown as
        // it was written, and holds no level back.
        if state.decided(field, at).is_some() {
            return Vec::new();
        }
        let sources = state.current(field, at);
        // NOTE(ts): only when `to` is the level. A value that arrives beside one
        // in the level's shape is for a person to settle, so it stays as it was
        // written.
        if sources.iter().any(|source| source.major == to) {
            return Vec::new();
        }
        let mut outdated = Vec::new();
        let mut migrated = BTreeSet::new();
        for ahead in state.current(field, at.ahead(to)) {
            let Some(by) = self
                .by_entry
                .get(&ahead.entry)
                .filter(|by| by.major == to && by.migrated)
            else {
                continue;
            };
            let is_of_another_form =
                from.is_some_and(|(own, from)| by.at.0 == *own && by.at.1 < from);
            let mut is_current = false;
            let mut is_known = false;
            for named in by.names_in(field) {
                if !is_of_another_form && sources.iter().any(|source| source.entry == named) {
                    is_current = true;
                    migrated.insert(named);
                }
                // The source is at the level or below. Every other name is of
                // a migrated value above it.
                is_known |= self
                    .by_entry
                    .get(&named)
                    .map(|named| named.major)
                    .or_else(|| self.set_aside.get(&named).copied())
                    .is_some_and(|major| major <= at.level);
            }
            // NOTE(ts): a value whose source this node holds as a header
            // alone, or not at all, may still be current. It is left alone.
            if !is_current && is_known {
                outdated.push(ahead.entry);
            }
        }
        let mut left: Vec<_> = sources
            .iter()
            .filter(|source| source.value.is_some() && !migrated.contains(&source.entry))
            .collect();
        // NOTE(ts): an outdated value would collide with what replaced its source
        // once the level rises, so one current entry is written again over it.
        // A second migrated value of one entry is equal to the first.
        if left.is_empty() && !outdated.is_empty() {
            left.extend(sources.first());
        }
        // NOTE(ts): the source was set aside and nothing it replaced came back.
        // The migrated value of it is taken back too.
        if sources.is_empty() && !outdated.is_empty() {
            return vec![Rewrite {
                ty: TypeName {
                    major: at.level,
                    ..key.ty.clone()
                },
                field: field.into(),
                value: None,
                names: outdated,
            }];
        }
        left.into_iter()
            .map(|source| {
                let mut names = vec![source.entry];
                names.extend(&outdated);
                names.extend(self.superseded(state, field, source.entry, to));
                Rewrite {
                    ty: TypeName {
                        major: source.major,
                        ..key.ty.clone()
                    },
                    field: field.into(),
                    value: source.value.clone(),
                    names,
                }
            })
            .collect()
    }

    /// The values that migrations to majors before `to` made from `source`.
    /// The migration to `to` takes their place.
    fn superseded(
        &self,
        state: &SubjectState,
        field: &str,
        source: EntryId,
        to: u32,
    ) -> Vec<EntryId> {
        state
            .fields
            .get(field)
            .into_iter()
            .flat_map(|held| &held.writes)
            .filter(|(id, write)| {
                write.migrated
                    && write.major < to
                    && self
                        .by_entry
                        .get(id)
                        .is_some_and(|by| by.names_in(field).any(|named| named == source))
            })
            .map(|(id, _)| *id)
            .collect()
    }
}

/// One accepted change that a node holds with its content.
#[derive(Clone, Copy)]
pub struct HeldChange<'a> {
    entry: EntryId,
    by: &'a Contribution,
    state: &'a State,
}

impl<'a> HeldChange<'a> {
    #[must_use]
    pub const fn entry(&self) -> EntryId {
        self.entry
    }

    #[must_use]
    pub const fn root(&self) -> Root {
        self.by.key.root
    }

    /// The type of its subject. The major is 0, since a subject is the same
    /// at every major.
    #[must_use]
    pub const fn ty(&self) -> &'a TypeName {
        &self.by.key.ty
    }

    #[must_use]
    pub const fn subject(&self) -> &'a Subject {
        &self.by.key.subject
    }

    /// Its chain and its number there.
    #[must_use]
    pub const fn at(&self) -> (ChainId, Sequence) {
        self.by.at
    }

    /// Whether it removes its subject.
    #[must_use]
    pub const fn removes(&self) -> bool {
        self.by.removal
    }

    /// Whether a node on the list of the root's owner wrote it for the owner,
    /// and so by no grant.
    #[must_use]
    pub const fn is_by_owner(&self) -> bool {
        matches!(self.by.wrote, Wrote::ForOwner)
    }

    /// What it sets `field` to, with `None` for a field that it deletes. `None`
    /// when it does not name the field.
    #[must_use]
    pub fn sets(&self, field: &str) -> Option<Option<&'a [u8]>> {
        let held = self.state.subjects.get(&self.by.key)?.fields.get(field)?;
        Some(held.writes.get(&self.entry)?.value.as_deref())
    }
}

/// What each field of one subject shows on a node that holds `records` and no
/// other change of it, at `level`.
///
/// A change of another subject among them plays no part. `published` is every
/// major that the founding of `root` and its level decisions name for the
/// type's package.
///
/// It is the rule a node shows its own state by, so a caller that leaves
/// some changes out sees what a node without them would show.
#[must_use]
pub fn shown_by<'a>(
    root: Root,
    ty: &TypeName,
    subject: &Subject,
    records: impl IntoIterator<Item = &'a Record>,
    level: u32,
    published: &BTreeSet<u32>,
) -> Vec<(Box<str>, Shown)> {
    let mut state = State::default();
    for record in records {
        let standing = Standing {
            in_chain: true,
            verdict: match record.shelf {
                Shelf::Accepted => Verdict::Accepted,
                Shelf::Held => Verdict::Held,
                Shelf::Quarantined => continue,
            },
            provisional: false,
            lacks: None,
        };
        state.index(root, record, &standing);
    }
    state
        .fields(root, ty, subject, At { level, published })
        .map(|(field, shown)| (field.into(), shown))
        .collect()
}

/// The fields `entry` wrote, when it changed the subject `key` names. A name
/// reaches no further than its own subject.
fn wrote<'a>(
    by_entry: &'a BTreeMap<EntryId, Contribution>,
    entry: &EntryId,
    key: &SubjectKey,
) -> &'a [Arc<str>] {
    by_entry
        .get(entry)
        .filter(|held| held.key == *key)
        .map_or(&[], |held| &held.fields)
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use myko_entry::{
        ActsBy, Authority, Change, Decision, FieldEdit, FieldEdits, Group, Keypair, ListVersion,
        MigrationId, NodeId, Opens, Payload, Place, Placed, PrincipalId, Round, RuleSet, Salt,
        Signer as _, Starts, Unsigned, Unverified, WallTime,
    };

    use super::*;
    use crate::verdict::Verdict;

    type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const FIELDS: [&str; 3] = ["a", "b", "c"];

    /// A small generator, so a run can be repeated from its seed.
    struct Draws(u64);

    impl Draws {
        fn below(&mut self, bound: usize) -> Outcome<usize> {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            let bound = u64::try_from(bound)?;
            Ok(usize::try_from(
                self.0.checked_rem(bound).ok_or("an empty range")?,
            )?)
        }

        /// Up to two of `entries`, and now and then one nobody holds.
        fn seen(&mut self, entries: &[Record], unheld: EntryId) -> Outcome<Seen> {
            let mut named = Vec::new();
            for _ in 0..self.below(3)? {
                if !entries.is_empty() {
                    let entry = entries.get(self.below(entries.len())?).ok_or("no entry")?;
                    named.push(entry.header().id());
                }
            }
            if self.below(8)? == 0 {
                named.push(unheld);
            }
            Ok(Seen::new(named))
        }
    }

    /// One change at `major`, made by a migration when `migrated` is set.
    fn record(
        root: Root,
        subject: &str,
        edit: Edit,
        salt: [u8; 32],
        major: u32,
        migrated: bool,
        decided: Option<RecordVersion>,
    ) -> Outcome<Record> {
        let key = Keypair::from_seed(&[7; 32]);
        let Root::Principal(owner) = root else {
            return Err("the root is a principal".into());
        };
        let group = match &edit {
            Edit::Fields(edits) if migrated => {
                MigrationId::of(&root, "state-check", major).group(edits)
            }
            _ => Group([0; 16]),
        };
        let content = Content::Change(Box::new(Change {
            writer: NodeId::of_first_key(&key.public()),
            made_for: owner,
            by: ActsBy::Designation(ListVersion::FIRST),
            group,
            origin: None,
            ty: TypeName::new("state-check", "Note", major),
            subject: Subject::Entity(subject.into()),
            edit,
            authority: decided.map_or(Authority::Relaxed, |version| {
                let round = Round {
                    number: 1,
                    proposer: NodeId::of_first_key(&key.public()),
                };
                Authority::Strict(Decision::new(
                    version,
                    ListVersion::FIRST,
                    round,
                    Vec::new(),
                ))
            }),
            fresh_proof: None,
            time: WallTime(0),
        }));
        let place = Place::First {
            key: key.public(),
            opens: Opens::Under(root),
        };
        let entry =
            Unsigned::new(RuleSet::CURRENT, Starts(1), place, &content, Salt(salt)).sign(&key);
        let verified = Unverified::from(Delivery::Full(entry)).verify(&key.public())?;
        let Placed::Durable(durable) = verified.placed() else {
            return Err("a chained entry is durable".into());
        };
        Ok(Record::new(durable, Shelf::Accepted))
    }

    /// The rule itself, over every write: of what takes part at `at`, the
    /// newest version the voters decided is current. Without one, all that no
    /// name replaces there is.
    fn by_the_rule(state: &SubjectState, field: &str, at: At<'_>) -> Vec<EntryId> {
        let writes = state.fields.get(field).into_iter();
        let part: Vec<_> = writes
            .flat_map(|held| &held.writes)
            .chain(&state.removals)
            .filter(|(_, write)| at.takes(write.major, write.migrated))
            .collect();
        let decided = part.iter().filter_map(|(_, write)| write.decided).max();
        let mut current: Vec<_> = part
            .into_iter()
            .filter(|(id, write)| match decided {
                Some(_) => write.decided == decided,
                None => !state.replaced(id, write.major, Some(field), at),
            })
            .map(|(id, write)| (write.height, *id))
            .collect();
        current.sort_by_key(|place| Reverse(*place));
        current.into_iter().map(|(_, id)| id).collect()
    }

    /// Every level a root can be read at here, with the majors published.
    fn levels() -> Vec<(u32, BTreeSet<u32>)> {
        vec![
            (1, BTreeSet::from([1])),
            (2, BTreeSet::from([1, 2])),
            (3, BTreeSet::from([1, 3])),
            (3, BTreeSet::from([1, 2, 3])),
        ]
    }

    /// The standing sets leave out only what is current at no level. Entries
    /// of three majors, some of them migrated, arrive, arrive again and leave
    /// in a random order, and each read agrees with the rule each time.
    #[test]
    fn what_is_read_is_what_no_name_replaces_after_every_arrival_and_departure() -> Outcome {
        let owner = PrincipalId::parse(&format!("principal-blake3:{}", "0".repeat(64)))?;
        let root = Root::Principal(owner);
        let mut draws = Draws(0x9e37_79b9_7f4a_7c15);
        let levels = levels();
        for round in 0..24_u8 {
            let mut entries: Vec<Record> = Vec::new();
            for number in 0..24_u8 {
                let mut salt = [round; 32];
                salt[0] = number;
                let unheld = EntryId::parse(&format!("entry-blake3:{}", "0".repeat(64)))?;
                let edit = if draws.below(4)? == 0 {
                    Edit::Remove(draws.seen(&entries, unheld)?)
                } else {
                    let mut edits = Vec::new();
                    for field in FIELDS {
                        if draws.below(2)? == 0 {
                            edits.push(FieldEdit {
                                field: field.into(),
                                value: (draws.below(4)? > 0).then(|| Payload::new(vec![number])),
                                seen: draws.seen(&entries, unheld)?,
                            });
                        }
                    }
                    FieldEdits::new(edits)
                        .map_or_else(|| Edit::Remove(Seen::default()), Edit::Fields)
                };
                let subject = if draws.below(5)? == 0 { "other" } else { "one" };
                let major = u32::try_from(draws.below(3)?)?.saturating_add(1);
                let migrated = draws.below(3)? == 0;
                // Rounds with few versions, with many and with none.
                let decided = (round % 3 != 0 && draws.below(6 / usize::from(round % 3))? == 0)
                    .then_some(RecordVersion(u64::from(number) / 2));
                entries.push(record(root, subject, edit, salt, major, migrated, decided)?);
            }
            let mut state = State::default();
            for _ in 0..80 {
                let mut moved = entries
                    .get(draws.below(entries.len())?)
                    .ok_or("no entry")?
                    .clone();
                if draws.below(3)? == 0 {
                    moved.shelf = Shelf::Held;
                }
                let standing = Standing {
                    in_chain: true,
                    verdict: if moved.shelf == Shelf::Held {
                        Verdict::Held
                    } else {
                        Verdict::Accepted
                    },
                    provisional: false,
                    lacks: None,
                };
                state.index(root, &moved, &standing);
                for held in state.subjects.values() {
                    for (level, published) in &levels {
                        let at = At {
                            level: *level,
                            published,
                        };
                        let any = held
                            .fields
                            .values()
                            .flat_map(|held| held.writes.values())
                            .chain(held.removals.values())
                            .any(|write| at.takes(write.major, write.migrated));
                        assert_eq!(held.is_known_at(at), any, "round {round}, level {level}");
                        for field in FIELDS {
                            let current: Vec<_> = held
                                .current(field, at)
                                .iter()
                                .map(|alternate| alternate.entry)
                                .collect();
                            assert_eq!(
                                current,
                                by_the_rule(held, field, at),
                                "round {round}, level {level}, {field}"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
