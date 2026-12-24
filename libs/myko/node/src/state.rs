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
//! The index lives in the node and is rebuilt from the journal at open. Each
//! read looks at one field's writes and the subject's removals, never at a
//! whole chain.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use myko_entry::{
    ChainId, Content, Delivery, Edit, EntityRef, EntryId, Height, Opened, Root, Seen, Sequence,
    Subject, TypeName,
};
use myko_journal::{Record, Shelf};

use crate::{
    level::{At, Rewrite},
    standing::Standing,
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
    Field(Box<str>),
    Subject,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SubjectKey {
    root: Root,
    ty: TypeName,
    subject: Subject,
}

impl SubjectKey {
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
}

/// One naming of an entry: where, by whom, at which major, and whether a
/// migration did it.
type Naming = (Scope, EntryId, u32, bool);

#[derive(Debug, Default, Clone)]
struct SubjectState {
    fields: BTreeMap<Box<str>, BTreeMap<EntryId, Write>>,
    removals: BTreeMap<EntryId, Write>,
    named: BTreeMap<EntryId, BTreeSet<Naming>>,
}

impl SubjectState {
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
            .values()
            .flat_map(BTreeMap::values)
            .chain(self.removals.values())
            .any(|write| at.takes(write.major, write.migrated))
    }

    /// Every write and removal that takes part at `at` and that no other one
    /// replaces in `field`, in a collision's order.
    fn current(&self, field: &str, at: At<'_>) -> Vec<Alternate> {
        let mut current: Vec<_> = self
            .fields
            .get(field)
            .into_iter()
            .flatten()
            .chain(&self.removals)
            .filter(|(id, write)| {
                at.takes(write.major, write.migrated)
                    && !self.replaced(id, write.major, Some(field), at)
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

    fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.removals.is_empty()
    }
}

/// What one accepted entry contributed, so it can be taken back if the
/// entry leaves the accepted shelf.
#[derive(Debug, Clone)]
struct Contribution {
    key: SubjectKey,
    fields: Vec<Box<str>>,
    removal: bool,
    names: Vec<(EntryId, Scope)>,
    major: u32,
    migrated: bool,
    at: (ChainId, Sequence),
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

/// The merged state of every subject a node holds accepted changes of.
#[derive(Debug, Default, Clone)]
pub struct State {
    subjects: BTreeMap<SubjectKey, SubjectState>,
    by_entry: BTreeMap<EntryId, Contribution>,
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
        if standing.shelf() == Shelf::Held {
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
                    let field: Box<str> = (*edit.field).into();
                    state.fields.entry(field.clone()).or_default().insert(
                        id,
                        Write {
                            value: edit.value.as_ref().map(|value| value.as_bytes().to_vec()),
                            height: edit.seen.height(),
                            major,
                            migrated,
                        },
                    );
                    name(&edit.seen, Scope::Field(field.clone()), state);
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
                    },
                );
                name(seen, Scope::Subject, state);
                contribution.removal = true;
            }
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

    /// Every subject under `root` that this node holds an accepted change
    /// of, each with its type at no major.
    pub fn subjects(&self, root: Root) -> impl Iterator<Item = (&TypeName, &Subject)> {
        self.subjects
            .keys()
            .filter(move |key| key.root == root)
            .map(|key| (&key.ty, &key.subject))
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

    fn forget(&mut self, id: &EntryId) {
        self.set_aside.remove(id);
        let Some(contribution) = self.by_entry.remove(id) else {
            return;
        };
        self.touch(&contribution.key);
        let Some(state) = self.subjects.get_mut(&contribution.key) else {
            return;
        };
        for field in &contribution.fields {
            if let Some(writes) = state.fields.get_mut(field) {
                writes.remove(id);
                if writes.is_empty() {
                    state.fields.remove(field);
                }
            }
        }
        if contribution.removal {
            state.removals.remove(id);
        }
        for (named, scope) in contribution.names {
            if let Some(names) = state.named.get_mut(&named) {
                names.remove(&(scope, *id, contribution.major, contribution.migrated));
                if names.is_empty() {
                    state.named.remove(&named);
                }
            }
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
                .map(|(_, writes)| writes)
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
        self.subjects
            .get(&SubjectKey::new(root, ty, subject))
            .filter(|state| state.is_known_at(at))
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
                .removals
                .iter()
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
        let Some(current) = self.current(root, ty, subject, field, at) else {
            return Shown::Unknown;
        };
        let mut alternates: Vec<Alternate> = Vec::new();
        for alternate in current {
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
        let mut entries: Vec<_> = self
            .by_entry
            .iter()
            .filter(|(_, by)| {
                by.migrated
                    && by.key.root == root
                    && &*by.key.ty.package == package
                    && by.major == major
            })
            .map(|(id, by)| (by.at, *id))
            .collect();
        entries.sort_unstable();
        entries.into_iter().map(|(_, id)| id).collect()
    }

    /// Every package and major under `root` that a migration wrote values at.
    pub fn migrations(&self, root: Root) -> BTreeSet<(std::sync::Arc<str>, u32)> {
        self.by_entry
            .values()
            .filter(|by| by.migrated && by.key.root == root)
            .map(|by| (by.key.ty.package.clone(), by.major))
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
    pub fn unmigrated(
        &self,
        root: Root,
        package: &str,
        at: At<'_>,
        to: u32,
    ) -> Vec<(TypeName, Subject, Vec<Rewrite>)> {
        self.subjects
            .iter()
            .filter(|(key, _)| key.root == root && &*key.ty.package == package)
            .map(|(key, state)| {
                let rewrites = state
                    .fields
                    .keys()
                    .flat_map(|field| self.unmigrated_in(key, state, field, at, to))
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
        at: At<'_>,
        to: u32,
    ) -> Vec<Rewrite> {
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
            let mut is_current = false;
            let mut is_known = false;
            for named in by.names_in(field) {
                if sources.iter().any(|source| source.entry == named) {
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
            .flatten()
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
