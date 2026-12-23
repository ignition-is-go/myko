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
//! State is a function of the set of accepted entries and of nothing else:
//! the arrival order, the clock and the entries' numbers play no part. A name
//! of an entry the node does not hold is kept, so the entry is replaced when
//! it arrives.
//!
//! The index lives in the node and is rebuilt from the journal at open. Each
//! read looks at one field's writes and the subject's removals, never at a
//! whole chain.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{Content, Delivery, Edit, EntryId, Opened, Root, Seen, Subject, TypeName};
use myko_journal::{Record, Shelf};

/// What a node shows for one field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// The node holds no accepted change of the subject.
    Unknown,
    /// The field was never set, or was deleted, or its subject removed.
    Absent,
    Value(Vec<u8>),
    /// Concurrent values, the greatest height first, then by entry id. The
    /// first is the one displayed. Every node picks it the same way.
    Collision(Vec<Vec<u8>>),
    /// Concurrent values, and a concurrent delete or removal of the field.
    /// The values are ordered as in a collision.
    CollisionWithAbsent(Vec<Vec<u8>>),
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

#[derive(Debug, Default, Clone)]
struct SubjectState {
    /// Each field's writes. `None` deletes the field.
    fields: BTreeMap<Box<str>, BTreeMap<EntryId, Option<Vec<u8>>>>,
    removals: BTreeSet<EntryId>,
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
                        edit.value.as_ref().map(|value| value.as_bytes().to_vec()),
                    );
                    name(&edit.seen, Scope::Field(field.clone()), state);
                    contribution.fields.push(field);
                }
            }
            Edit::Remove(seen) => {
                state.removals.insert(id);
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

    /// An entry's height in one field: one more than the greatest height of
    /// the held entries it names there, deletes and removals included. It
    /// follows from what the change had seen, so it is never stored.
    fn height(&self, state: &SubjectState, entry: EntryId, field: &str) -> u64 {
        let in_field = |id: &EntryId| {
            state.removals.contains(id)
                || state
                    .fields
                    .get(field)
                    .is_some_and(|writes| writes.contains_key(id))
        };
        let predecessors = |id: &EntryId| -> Vec<EntryId> {
            self.by_entry
                .get(id)
                .into_iter()
                .flat_map(|contribution| contribution.names.iter())
                .filter(|(named, scope)| {
                    in_field(named)
                        && match scope {
                            Scope::Subject => true,
                            Scope::Field(named_field) => &**named_field == field,
                        }
                })
                .map(|(named, _)| *named)
                .collect()
        };
        // NOTE(ts): a walk with its own stack, so a long history cannot
        // overflow the thread's.
        let mut heights: BTreeMap<EntryId, u64> = BTreeMap::new();
        let mut stack = vec![entry];
        while let Some(top) = stack.last().copied() {
            if heights.contains_key(&top) {
                stack.pop();
                continue;
            }
            let named = predecessors(&top);
            let waiting: Vec<_> = named
                .iter()
                .filter(|id| !heights.contains_key(id))
                .copied()
                .collect();
            if waiting.is_empty() {
                let below = named
                    .iter()
                    .filter_map(|id| heights.get(id))
                    .max()
                    .copied()
                    .unwrap_or(0);
                heights.insert(top, below.saturating_add(1));
                stack.pop();
            } else {
                stack.extend(waiting);
            }
        }
        heights.get(&entry).copied().unwrap_or(1)
    }

    /// The current entries of one field: every write and removal that no
    /// accepted change replaces there, the greatest height first, then by
    /// entry id.
    pub fn current(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        field: &str,
    ) -> Option<Vec<(EntryId, Option<Vec<u8>>)>> {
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
            .map(|(id, value)| (*id, value.clone()))
            .chain(
                state
                    .removals
                    .iter()
                    .filter(|id| !state.replaced_in(id, field))
                    .map(|id| (*id, None)),
            )
            .collect();
        current
            .sort_by_cached_key(|(id, _)| (std::cmp::Reverse(self.height(state, *id, field)), *id));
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
                    .map(|(id, _)| id),
            );
        }
        // NOTE(ts): a removal replaced in one field still stands in the
        // fields no change set after it.
        seen.extend(state.removals.iter().filter(|id| {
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
        let absent = current.iter().any(|(_, value)| value.is_none());
        let mut values: Vec<Vec<u8>> = Vec::new();
        for value in current.into_iter().filter_map(|(_, value)| value) {
            // NOTE(ts): equal concurrent values agree, so there is nothing
            // for a person to settle between them.
            if !values.contains(&value) {
                values.push(value);
            }
        }
        match (values.len(), absent) {
            (0, _) => Shown::Absent,
            (1, false) => Shown::Value(values.remove(0)),
            (_, false) => Shown::Collision(values),
            (_, true) => Shown::CollisionWithAbsent(values),
        }
    }
}
