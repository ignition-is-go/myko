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
//! The index lives in the node and is rebuilt from the journal at open. It
//! keeps, beside every write, the ones no change replaces. A read looks at
//! those alone, so it costs the same however often a field was written.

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
struct FieldState {
    writes: BTreeMap<EntryId, Write>,
    /// The writes no change replaces here.
    standing: BTreeSet<EntryId>,
}

#[derive(Debug, Default, Clone)]
struct SubjectState {
    fields: BTreeMap<Box<str>, FieldState>,
    /// Each removal, with the height it stated.
    removals: BTreeMap<EntryId, Height>,
    /// The removals no change replaces in every field. One can still be
    /// replaced in some fields.
    standing: BTreeSet<EntryId>,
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

    /// Brings the standing sets in line for `entry` where `scope` reaches.
    /// `fields` are the fields `entry` wrote.
    fn settle(&mut self, entry: &EntryId, scope: &Scope, fields: &[Box<str>]) {
        let fields = match scope {
            Scope::Field(field) => std::slice::from_ref(field),
            Scope::Subject => fields,
        };
        for field in fields {
            let replaced = self.replaced_in(entry, field);
            if let Some(held) = self.fields.get_mut(field) {
                if !replaced && held.writes.contains_key(entry) {
                    held.standing.insert(*entry);
                } else {
                    held.standing.remove(entry);
                }
            }
        }
        if *scope == Scope::Subject {
            let replaced = self
                .named
                .get(entry)
                .is_some_and(|names| names.iter().any(|(scope, _)| *scope == Scope::Subject));
            if !replaced && self.removals.contains_key(entry) {
                self.standing.insert(*entry);
            } else {
                self.standing.remove(entry);
            }
        }
    }

    /// Every write and removal that no accepted change replaces in `field`,
    /// in a collision's order.
    fn current(&self, field: &str) -> Vec<Alternate> {
        let writes = self.fields.get(field).into_iter().flat_map(|held| {
            held.standing.iter().filter_map(|id| {
                held.writes.get(id).map(|write| Alternate {
                    value: write.value.clone(),
                    height: write.height,
                    entry: *id,
                })
            })
        });
        let removals = self
            .standing
            .iter()
            .filter(|id| !self.replaced_in(id, field))
            .filter_map(|id| {
                self.removals.get(id).map(|height| Alternate {
                    value: None,
                    height: *height,
                    entry: *id,
                })
            });
        let mut current: Vec<_> = writes.chain(removals).collect();
        current.sort_by_key(|alternate| Reverse((alternate.height, alternate.entry)));
        current
    }

    fn shown(&self, field: &str) -> Shown {
        let mut alternates: Vec<Alternate> = Vec::new();
        for alternate in self.current(field) {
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
                    let held = state.fields.entry(field.clone()).or_default();
                    held.writes.insert(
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
        for (named, scope) in &contribution.names {
            state.settle(
                named,
                scope,
                wrote(&self.by_entry, named, &contribution.key),
            );
        }
        state.settle(&id, &Scope::Subject, &contribution.fields);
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
            let name = (scope, *id);
            if let Some(names) = state.named.get_mut(&named) {
                names.remove(&name);
                if names.is_empty() {
                    state.named.remove(&named);
                }
            }
            let fields = wrote(&self.by_entry, &named, &contribution.key);
            state.settle(&named, &name.0, fields);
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
                .filter_map(move |(_, held)| held.writes.get(id).map(|write| write.height));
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
        self.held(root, ty, subject)
            .map(|state| state.current(field))
    }

    /// The subject's state, when the node holds an accepted change of it.
    fn held(&self, root: Root, ty: &TypeName, subject: &Subject) -> Option<&SubjectState> {
        let key = SubjectKey {
            root,
            ty: ty.clone(),
            subject: subject.clone(),
        };
        self.subjects.get(&key).filter(|state| !state.is_empty())
    }

    /// What a removal of the subject names: every entry current in any
    /// field, and every removal no change replaces in every field.
    pub fn seen_by_removal(&self, root: Root, ty: &TypeName, subject: &Subject) -> Seen {
        let Some(state) = self.held(root, ty, subject) else {
            return Seen::default();
        };
        // NOTE(ts): a removal replaced in one field still stands in the
        // fields no change set after it.
        let writes = state.fields.values().flat_map(|held| &held.standing);
        Seen::new(writes.chain(&state.standing).copied().collect())
    }

    pub fn shown(&self, root: Root, ty: &TypeName, subject: &Subject, field: &str) -> Shown {
        self.held(root, ty, subject)
            .map_or(Shown::Unknown, |state| state.shown(field))
    }

    /// Every field any accepted change of the subject set or deleted, in
    /// order, with what the node shows for it.
    pub fn fields(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> impl Iterator<Item = (&str, Shown)> {
        self.held(root, ty, subject).into_iter().flat_map(|state| {
            state
                .fields
                .keys()
                .map(|field| (&**field, state.shown(field)))
        })
    }

    /// Every subject the node holds an accepted change of under `root`,
    /// removed ones included, ordered by type.
    pub fn subjects(&self, root: Root) -> impl Iterator<Item = (&TypeName, &Subject)> {
        self.subjects
            .iter()
            .filter(move |(key, state)| key.root == root && !state.is_empty())
            .map(|(key, _)| (&key.ty, &key.subject))
    }
}

/// The fields `entry` wrote, when it changed the subject `key` names. A name
/// reaches no further than its own subject.
fn wrote<'a>(
    by_entry: &'a BTreeMap<EntryId, Contribution>,
    entry: &EntryId,
    key: &SubjectKey,
) -> &'a [Box<str>] {
    by_entry
        .get(entry)
        .filter(|held| held.key == *key)
        .map_or(&[], |held| &held.fields)
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use myko_entry::{
        ActsBy, Authority, Change, FieldEdit, FieldEdits, Group, Keypair, ListVersion, NodeId,
        Opens, Payload, Place, Placed, PrincipalId, RuleSet, Salt, Signer as _, Starts, Unsigned,
        Unverified, WallTime,
    };

    use super::*;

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

    fn record(owner: PrincipalId, subject: &str, edit: Edit, salt: [u8; 32]) -> Outcome<Record> {
        let key = Keypair::from_seed(&[7; 32]);
        let content = Content::Change(Box::new(Change {
            writer: NodeId::of_first_key(&key.public()),
            made_for: owner,
            by: ActsBy::Designation(ListVersion::FIRST),
            group: Group([0; 16]),
            ty: TypeName::new("state-check", "Note", 1),
            subject: Subject::Entity(subject.into()),
            edit,
            authority: Authority::Relaxed,
            fresh_proof: None,
            time: WallTime(0),
        }));
        let place = Place::First {
            key: key.public(),
            opens: Opens::Under(Root::Principal(owner)),
        };
        let entry =
            Unsigned::new(RuleSet::CURRENT, Starts(1), place, &content, Salt(salt)).sign(&key);
        let verified = Unverified::from(Delivery::Full(entry)).verify(&key.public())?;
        let Placed::Durable(durable) = verified.placed() else {
            return Err("a chained entry is durable".into());
        };
        Ok(Record::new(durable, Shelf::Accepted))
    }

    /// The rule itself, over every write: what no name replaces is current.
    fn by_the_rule(state: &SubjectState, field: &str) -> Vec<EntryId> {
        let writes = state.fields.get(field).into_iter();
        let mut current: Vec<_> = writes
            .flat_map(|held| held.writes.iter().map(|(id, write)| (write.height, *id)))
            .chain(state.removals.iter().map(|(id, height)| (*height, *id)))
            .filter(|(_, id)| !state.replaced_in(id, field))
            .collect();
        current.sort_by_key(|place| Reverse(*place));
        current.into_iter().map(|(_, id)| id).collect()
    }

    /// The standing sets are a copy of what the names say. Entries arrive,
    /// arrive again and leave in a random order, and the two agree each time.
    #[test]
    fn what_stands_is_what_no_name_replaces_after_every_arrival_and_departure() -> Outcome {
        let owner = PrincipalId::parse(&format!("principal-blake3:{}", "0".repeat(64)))?;
        let root = Root::Principal(owner);
        let mut draws = Draws(0x9e37_79b9_7f4a_7c15);
        for round in 0..12_u8 {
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
                entries.push(record(owner, subject, edit, salt)?);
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
                state.index(root, &moved);
                for held in state.subjects.values() {
                    for field in FIELDS {
                        let current: Vec<_> = held
                            .current(field)
                            .iter()
                            .map(|alternate| alternate.entry)
                            .collect();
                        assert_eq!(current, by_the_rule(held, field), "round {round}, {field}");
                    }
                }
            }
        }
        Ok(())
    }
}
