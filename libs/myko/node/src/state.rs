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
//! The index lives in the node and is rebuilt from the journal at open. Each
//! read looks at one field's writes and the subject's removals, never at a
//! whole chain.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use myko_entry::{Content, Delivery, Edit, EntryId, Height, Opened, Root, Seen, Subject, TypeName};
use myko_journal::{Record, Shelf};

/// What a node shows for one field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// The node holds no accepted change of the subject.
    Unknown,
    /// The field was never set, or was deleted, or its subject removed.
    Absent,
    Value(Vec<u8>),
    /// Concurrent changes that do not agree, the greatest height first, then
    /// the greatest entry id. The first is the one displayed. Every node that
    /// holds them picks it the same way.
    Collision(Vec<Alternate>),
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

/// One write of one field, as its writer stated it.
#[derive(Debug, Clone)]
struct Write {
    /// `None` deletes the field.
    value: Option<Vec<u8>>,
    height: Height,
}

#[derive(Debug, Default, Clone)]
struct SubjectState {
    fields: BTreeMap<Box<str>, BTreeMap<EntryId, Write>>,
    /// Each removal, with the height it stated.
    removals: BTreeMap<EntryId, Height>,
    /// For each named entry, who named it and where.
    named: BTreeMap<EntryId, BTreeSet<(Scope, EntryId)>>,
}

impl SubjectState {
    fn replaced_in(&self, entry: &EntryId, field: &str) -> bool {
        self.named.get(entry).is_some_and(|names| {
            names.iter().any(|(scope, _)| match scope {
                Scope::Subject => true,
                Scope::Field(named) => &**named == field,
            })
        })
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
}

/// The merged state of every subject a node holds accepted changes of.
#[derive(Debug, Default, Clone)]
pub struct State {
    subjects: BTreeMap<SubjectKey, SubjectState>,
    by_entry: BTreeMap<EntryId, Contribution>,
}

impl State {
    /// Takes `record` into the state when it is an accepted change with its
    /// content, and takes it out otherwise. Running it twice changes nothing.
    pub fn index(&mut self, root: Root, record: &Record) {
        let id = record.header().id();
        self.forget(&id);
        if record.shelf != Shelf::Accepted {
            return;
        }
        let Delivery::Full(entry) = record.delivery() else {
            return;
        };
        let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
            return;
        };
        let key = SubjectKey {
            root,
            ty: change.ty.clone(),
            subject: change.subject.clone(),
        };
        let state = self.subjects.entry(key.clone()).or_default();
        let mut contribution = Contribution {
            key,
            fields: Vec::new(),
            removal: false,
            names: Vec::new(),
        };
        let mut name = |seen: &Seen, scope: Scope, state: &mut SubjectState| {
            for named in seen.entries() {
                state
                    .named
                    .entry(*named)
                    .or_default()
                    .insert((scope.clone(), id));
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
                        },
                    );
                    name(&edit.seen, Scope::Field(field.clone()), state);
                    contribution.fields.push(field);
                }
            }
            Edit::Remove(seen) => {
                state.removals.insert(id, seen.height());
                name(seen, Scope::Subject, state);
                contribution.removal = true;
            }
        }
        self.by_entry.insert(id, contribution);
    }

    fn forget(&mut self, id: &EntryId) {
        let Some(contribution) = self.by_entry.remove(id) else {
            return;
        };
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
                names.remove(&(scope, *id));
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
        let key = SubjectKey {
            root,
            ty: ty.clone(),
            subject: subject.clone(),
        };
        let Some(state) = self.subjects.get(&key) else {
            return Height::FIRST;
        };
        Height::above(named.entries().iter().flat_map(|id| {
            let writes = state
                .fields
                .iter()
                .filter(move |(name, _)| field.is_none_or(|field| &***name == field))
                .filter_map(move |(_, writes)| writes.get(id).map(|write| write.height));
            writes.chain(state.removals.get(id).copied())
        }))
    }

    /// The current entries of one field: every write and removal that no
    /// accepted change replaces there, in a collision's order.
    pub fn current(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        field: &str,
    ) -> Option<Vec<Alternate>> {
        let key = SubjectKey {
            root,
            ty: ty.clone(),
            subject: subject.clone(),
        };
        let state = self.subjects.get(&key).filter(|state| !state.is_empty())?;
        let mut current: Vec<_> = state
            .fields
            .get(field)
            .into_iter()
            .flatten()
            .filter(|(id, _)| !state.replaced_in(id, field))
            .map(|(id, write)| Alternate {
                value: write.value.clone(),
                height: write.height,
                entry: *id,
            })
            .chain(
                state
                    .removals
                    .iter()
                    .filter(|(id, _)| !state.replaced_in(id, field))
                    .map(|(id, height)| Alternate {
                        value: None,
                        height: *height,
                        entry: *id,
                    }),
            )
            .collect();
        current.sort_by_key(|alternate| Reverse((alternate.height, alternate.entry)));
        Some(current)
    }

    /// What a removal of the subject names: every entry current in any
    /// field, and every removal no change replaces in every field.
    pub fn seen_by_removal(&self, root: Root, ty: &TypeName, subject: &Subject) -> Seen {
        let key = SubjectKey {
            root,
            ty: ty.clone(),
            subject: subject.clone(),
        };
        let Some(state) = self.subjects.get(&key) else {
            return Seen::default();
        };
        let mut seen = Vec::new();
        for field in state.fields.keys() {
            seen.extend(
                self.current(root, ty, subject, field)
                    .into_iter()
                    .flatten()
                    .map(|alternate| alternate.entry),
            );
        }
        // NOTE(ts): a removal replaced in one field still stands in the
        // fields no change set after it.
        seen.extend(state.removals.keys().filter(|id| {
            !state
                .named
                .get(id)
                .is_some_and(|names| names.iter().any(|(scope, _)| *scope == Scope::Subject))
        }));
        Seen::new(seen)
    }

    pub fn shown(&self, root: Root, ty: &TypeName, subject: &Subject, field: &str) -> Shown {
        let Some(current) = self.current(root, ty, subject, field) else {
            return Shown::Unknown;
        };
        let mut alternates: Vec<Alternate> = Vec::new();
        for alternate in current {
            // NOTE(ts): equal concurrent values agree, and so do two
            // absences, so there is nothing for a person to settle.
            if !alternates
                .iter()
                .any(|listed| listed.value == alternate.value)
            {
                alternates.push(alternate);
            }
        }
        if alternates.len() > 1 {
            return Shown::Collision(alternates);
        }
        alternates
            .pop()
            .and_then(|only| only.value)
            .map_or(Shown::Absent, Shown::Value)
    }
}
