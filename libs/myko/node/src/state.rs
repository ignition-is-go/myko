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
//! The index lives in the node. It keeps the writes that can still be current
//! at some level, and the few others that something still in memory needs. A
//! write that is replaced at every level is left on the disk with the names it
//! made. It counts again only when an entry leaves the accepted shelf, and
//! then the index reads the subject back. Every entry left on the disk was
//! named by a later one, so following the names from what is in memory finds
//! all of them.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    ChainId, Change, Content, Delivery, Edit, EntityRef, EntryId, Height, Opened, Root, Seen,
    Sequence, Subject, TypeName,
};
use myko_journal::{Journal, JournalError, Record, Shelf};

use crate::{
    few::Few,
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
    value: Option<Box<[u8]>>,
    height: Height,
    major: u32,
    /// Whether a migration wrote it.
    migrated: bool,
    /// Whether no change replaces it at every level.
    stands: bool,
}

/// One naming of an entry: where, by whom, at which major, and whether a
/// migration did it.
type Naming = (Scope, EntryId, u32, bool);

#[derive(Debug, Default, Clone)]
struct FieldState {
    writes: Few<EntryId, Write>,
}

#[derive(Debug, Default, Clone)]
struct SubjectState {
    fields: Few<Arc<str>, FieldState>,
    /// One stands until a change replaces it in every field at every level.
    removals: Few<EntryId, Write>,
    named: Few<EntryId, Few<Naming, ()>>,
    /// Whether some entry of the subject may have been left on the disk.
    folded: bool,
}

impl SubjectState {
    /// Whether some change replaces `entry` in `field` at every level where
    /// `entry`, stated as `write`, takes part. One written at the same major
    /// does, unless only it needs its major to have been published. `None`
    /// asks for one that does in every field.
    ///
    /// The change that replaces it takes part wherever `entry` does, so what
    /// this leaves out of the standing sets is never current.
    fn settled(&self, entry: &EntryId, write: &Write, field: Option<&str>) -> bool {
        self.named.get(entry).is_some_and(|names| {
            names.keys().any(|(scope, _, by, migrated)| {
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
            if let Some(write) = self
                .fields
                .get_mut(field)
                .and_then(|held| held.writes.get_mut(entry))
            {
                write.stands = stands;
            }
        }
        if *scope == Scope::Subject {
            let stands = self
                .removals
                .get(entry)
                .is_some_and(|removal| !self.settled(entry, removal, None));
            if let Some(removal) = self.removals.get_mut(entry) {
                removal.stands = stands;
            }
        }
    }

    /// The standing writes of `field`.
    fn writes(&self, field: &str) -> impl Iterator<Item = (&EntryId, &Write)> {
        self.fields
            .get(field)
            .into_iter()
            .flat_map(|held| held.writes.iter())
            .filter(|(_, write)| write.stands)
    }

    /// The standing removals.
    fn removed(&self) -> impl Iterator<Item = (&EntryId, &Write)> {
        self.removals.iter().filter(|(_, removal)| removal.stands)
    }

    /// Whether a change that takes part at `at` replaces `entry`, written at
    /// `major`, in `field`. `None` asks for one that does in every field.
    fn replaced(&self, entry: &EntryId, major: u32, field: Option<&str>, at: At<'_>) -> bool {
        self.named.get(entry).is_some_and(|names| {
            names.keys().any(|(scope, _, by, migrated)| {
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

    /// Every write and removal that takes part at `at` and that no other one
    /// replaces in `field`, in a collision's order.
    fn current(&self, field: &str, at: At<'_>) -> Vec<Alternate> {
        let mut current: Vec<_> = self
            .writes(field)
            .chain(self.removed())
            .filter(|(id, write)| {
                at.takes(write.major, write.migrated)
                    && !self.replaced(id, write.major, Some(field), at)
            })
            .map(|(id, write)| Alternate {
                value: write.value.as_ref().map(|value| value.to_vec()),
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
///
/// `names` leaves out the entries that are on the disk.
#[derive(Debug, Clone)]
struct Contribution {
    key: Arc<SubjectKey>,
    fields: Vec<Arc<str>>,
    removal: bool,
    names: Vec<(EntryId, Scope)>,
    major: u32,
    migrated: bool,
    /// Its place, when a migration made it.
    at: Option<Box<(ChainId, Sequence)>>,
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
    subjects: BTreeMap<Arc<SubjectKey>, SubjectState>,
    /// Each name of a package, a type or a field, once.
    texts: BTreeSet<Arc<str>>,
    by_entry: BTreeMap<EntryId, Contribution>,
    /// The major of each permitted change that this node holds with its
    /// content and that does not stand. It takes no part in what is shown. A migration
    /// reads it, to tell a source that was set aside from one not held.
    set_aside: BTreeMap<EntryId, u32>,
    /// The entries on the disk that name one in memory, with how many times.
    /// The index keeps those namings and nothing else of them.
    witnesses: BTreeMap<EntryId, usize>,
    /// What migrations named. A migration asks at which major it was written.
    sources: BTreeSet<EntryId>,
    /// The entries whose mark changed since the last call of
    /// [`State::marks`].
    touched: BTreeSet<EntryId>,
}

/// What the index holds of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Whole,
    /// Its names of entries that are held whole.
    Witness,
}

/// An entry that arrived or changed shelf.
pub struct Moving {
    pub root: Root,
    pub record: Record,
    pub standing: Standing,
    /// Whether it may have been in the state.
    pub was_accepted: bool,
}

/// What the state asks of the answer the rules give.
pub trait Judges {
    fn root_of(&self, chain: &ChainId) -> Option<Root>;

    /// Whether `record` lies on the accepted shelf, whatever shelf it
    /// carries.
    fn accepts(&self, record: &Record) -> bool;
}

/// Where the state reads what it left on the disk.
pub struct Past<'a, J> {
    journal: &'a J,
    judges: &'a dyn Judges,
    /// The entries that are not in the state yet, or not out of it.
    moving: BTreeSet<EntryId>,
}

/// A change as the state reads it.
struct Stated {
    key: SubjectKey,
    change: Box<Change>,
    migrated: bool,
    at: (ChainId, Sequence),
}

impl Stated {
    fn of(root: Root, record: &Record) -> Option<Self> {
        let Delivery::Full(entry) = record.delivery() else {
            return None;
        };
        let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
            return None;
        };
        Some(Self {
            key: SubjectKey::new(root, &change.ty, &change.subject),
            migrated: change.migration(&root).is_some(),
            change,
            at: (record.header().chain(), record.number()),
        })
    }

    /// Every entry it names.
    fn names(&self) -> Vec<EntryId> {
        match &self.change.edit {
            Edit::Fields(edits) => edits
                .edits()
                .iter()
                .flat_map(|edit| edit.seen.entries())
                .copied()
                .collect(),
            Edit::Remove(seen) => seen.entries().to_vec(),
        }
    }

    /// The heights it states in `field`, or in any when there is none. A
    /// removal states one for every field.
    fn heights(&self, field: Option<&str>) -> Vec<Height> {
        match &self.change.edit {
            Edit::Fields(edits) => edits
                .edits()
                .iter()
                .filter(|edit| field.is_none_or(|field| &*edit.field == field))
                .map(|edit| edit.seen.height())
                .collect(),
            Edit::Remove(seen) => vec![seen.height()],
        }
    }
}

impl<'a, J: Journal> Past<'a, J> {
    pub const fn new(journal: &'a J, judges: &'a dyn Judges, moving: BTreeSet<EntryId>) -> Self {
        Self {
            journal,
            judges,
            moving,
        }
    }

    /// The change `id`, with whether it is accepted.
    fn change(&self, id: &EntryId) -> Result<Option<(Stated, bool)>, JournalError> {
        let Some(record) = self.journal.entry(id)? else {
            return Ok(None);
        };
        Ok(self
            .judges
            .root_of(&record.header().chain())
            .and_then(|root| Stated::of(root, &record))
            .map(|stated| (stated, self.judges.accepts(&record))))
    }
}

impl State {
    /// Takes each of `moving` into the state when it is an accepted change
    /// with its content, and takes it out otherwise. Then it leaves on the
    /// disk what nothing in memory needs.
    ///
    /// The journal and the engine hold every one of them already.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read. The state is of no use
    /// then.
    pub fn index<J: Journal>(
        &mut self,
        moving: &[Moving],
        journal: &J,
        judges: &dyn Judges,
    ) -> Result<(), JournalError> {
        let ids = moving.iter().map(|one| one.record.header().id()).collect();
        let past = Past::new(journal, judges, ids);
        let mut queue = Vec::new();
        for one in moving {
            self.index_one(one, &past, &mut queue)?;
        }
        self.fold(queue);
        Ok(())
    }

    fn index_one<J: Journal>(
        &mut self,
        one: &Moving,
        past: &Past<'_, J>,
        queue: &mut Vec<EntryId>,
    ) -> Result<(), JournalError> {
        let id = one.record.header().id();
        let stated = Stated::of(one.root, &one.record);
        if one.was_accepted
            && let Some(stated) = &stated
        {
            self.read_back(&stated.key, past, queue)?;
        }
        self.forget(&id);
        // NOTE(ts): a refused change is held as its header would be, so it
        // is no source that was set aside.
        let Some(stated) = stated.filter(|_| one.standing.is_permitted()) else {
            return Ok(());
        };
        if one.standing.shelf() == Shelf::Held {
            self.set_aside.insert(id, stated.change.ty.major);
            return Ok(());
        }
        let mut on_disk = BTreeSet::new();
        for named in stated.names() {
            if self.by_entry.contains_key(&named) || past.moving.contains(&named) {
                continue;
            }
            // NOTE(ts): a migration asks at which major what it names was
            // written, whatever subject that is in.
            if stated.migrated {
                if let Some((source, true)) = past.change(&named)? {
                    self.read_back(&source.key, past, queue)?;
                }
            } else if self
                .subjects
                .get(&stated.key)
                .is_some_and(|state| state.folded)
                && let Some((source, true)) = past.change(&named)?
                && source.key == stated.key
            {
                on_disk.insert(named);
            }
        }
        self.insert(id, &stated, &on_disk);
        queue.push(id);
        queue.extend(stated.names());
        let named = self
            .subjects
            .get(&stated.key)
            .and_then(|state| state.named.get(&id));
        queue.extend(
            named
                .into_iter()
                .flat_map(Few::keys)
                .map(|(_, by, _, _)| *by),
        );
        Ok(())
    }

    /// Reads every entry of a subject back into memory, when some may be on
    /// the disk.
    fn read_back<J: Journal>(
        &mut self,
        key: &SubjectKey,
        past: &Past<'_, J>,
        queue: &mut Vec<EntryId>,
    ) -> Result<(), JournalError> {
        if !self.subjects.get(key).is_some_and(|state| state.folded) {
            return Ok(());
        }
        let Some(state) = self.subjects.remove(key) else {
            return Ok(());
        };
        let mut found: BTreeSet<EntryId> = state
            .fields
            .values()
            .flat_map(|held| held.writes.keys())
            .chain(state.removals.keys())
            .copied()
            .collect();
        for (_, by, _, _) in state.named.values().flat_map(Few::keys) {
            found.insert(*by);
        }
        for id in &found {
            self.touched.insert(*id);
            self.by_entry.remove(id);
            self.witnesses.remove(id);
        }
        let mut left: Vec<EntryId> = found.iter().copied().collect();
        while let Some(id) = left.pop() {
            let Some((stated, accepted)) = past.change(&id)? else {
                continue;
            };
            if stated.key != *key {
                continue;
            }
            left.extend(
                stated
                    .names()
                    .into_iter()
                    .filter(|name| found.insert(*name)),
            );
            if accepted {
                self.insert(id, &stated, &BTreeSet::new());
                queue.push(id);
            }
        }
        Ok(())
    }

    /// Takes an accepted change in. `on_disk` are the entries it names that
    /// are replaced at every level already, so one more name changes nothing.
    fn insert(&mut self, id: EntryId, stated: &Stated, on_disk: &BTreeSet<EntryId>) {
        self.touched.insert(id);
        let major = stated.change.ty.major;
        let migrated = stated.migrated;
        let key = self.key(&stated.key);
        let state = self.subjects.entry(Arc::clone(&key)).or_default();
        let mut contribution = Contribution {
            key,
            fields: Vec::new(),
            removal: false,
            names: Vec::new(),
            major,
            migrated,
            at: migrated.then(|| Box::new(stated.at)),
        };
        let mut name = |seen: &Seen, scope: Scope, state: &mut SubjectState| {
            for named in seen.entries().iter().filter(|id| !on_disk.contains(id)) {
                if let Some(names) = state.named.or_default(named) {
                    names.insert((scope.clone(), id, major, migrated), ());
                }
                contribution.names.push((*named, scope.clone()));
            }
        };
        match &stated.change.edit {
            Edit::Fields(edits) => {
                for edit in edits.edits() {
                    let field = text(&mut self.texts, &edit.field);
                    let write = Write {
                        value: edit.value.as_ref().map(|value| value.as_bytes().into()),
                        height: edit.seen.height(),
                        major,
                        migrated,
                        stands: true,
                    };
                    if let Some(held) = state.fields.or_default(&field) {
                        held.writes.insert(id, write);
                    }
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
                        stands: true,
                    },
                );
                name(seen, Scope::Subject, state);
                contribution.removal = true;
            }
        }
        if migrated {
            self.sources
                .extend(contribution.names.iter().map(|(named, _)| *named));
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

    /// `key` as the index holds it, with every name in it shared.
    fn key(&mut self, key: &SubjectKey) -> Arc<SubjectKey> {
        if let Some((held, _)) = self.subjects.get_key_value(key) {
            return Arc::clone(held);
        }
        let mut key = key.clone();
        key.ty.package = text(&mut self.texts, &key.ty.package);
        key.ty.name = text(&mut self.texts, &key.ty.name);
        Arc::new(key)
    }

    /// Whether nothing in memory needs `id`: it is replaced everywhere at
    /// every level where it takes part, every name it made is of an entry the
    /// node holds, and no migration made it or named it.
    fn is_spent(&self, id: &EntryId) -> bool {
        let Some(by) = self.by_entry.get(id) else {
            return false;
        };
        let Some(state) = self.subjects.get(&by.key) else {
            return false;
        };
        let replaced = |write: Option<&Write>, field| {
            write.is_some_and(|write| state.settled(id, write, field))
        };
        !by.migrated
            && !self.sources.contains(id)
            && (!by.removal || replaced(state.removals.get(id), None))
            // The last write of a field stays, so the field stays listed.
            && by.fields.iter().all(|field| {
                state.fields.get(field).is_some_and(|held| {
                    held.writes.len() > 1 && replaced(held.writes.get(id), Some(field))
                })
            })
            && by.names.iter().all(|(named, _)| {
                self.by_entry
                    .get(named)
                    .is_some_and(|named| named.key == by.key)
            })
    }

    /// Leaves on the disk every entry of `queue` that nothing in memory needs,
    /// and those that this frees in turn.
    fn fold(&mut self, mut queue: Vec<EntryId>) {
        while let Some(id) = queue.pop() {
            if !self.is_spent(&id) {
                continue;
            }
            let Some(by) = self.by_entry.remove(&id) else {
                continue;
            };
            let Some(state) = self.subjects.get_mut(&by.key) else {
                continue;
            };
            self.touched.insert(id);
            state.folded = true;
            for field in &by.fields {
                if let Some(held) = state.fields.get_mut(field) {
                    held.writes.remove(&id);
                }
            }
            state.removals.remove(&id);
            if !by.names.is_empty() {
                self.witnesses.insert(id, by.names.len());
            }
            let named = state.named.remove(&id).unwrap_or_default();
            for (_, namer, _, _) in named.keys().cloned() {
                if let Some(namer_by) = self.by_entry.get_mut(&namer) {
                    namer_by.names.retain(|(named, _)| *named != id);
                    queue.push(namer);
                } else if let Some(left) = self.witnesses.get_mut(&namer) {
                    *left = left.saturating_sub(1);
                    if *left == 0 {
                        self.witnesses.remove(&namer);
                        self.touched.insert(namer);
                    }
                }
            }
        }
    }

    /// How many changes the index holds whole.
    pub fn held(&self) -> usize {
        self.by_entry.len()
    }

    /// Notes a change that is held and does not stand, when an index is
    /// restored.
    pub fn put_aside(&mut self, root: Root, record: &Record, standing: &Standing) {
        if standing.is_permitted()
            && standing.shelf() == Shelf::Held
            && let Some(stated) = Stated::of(root, record)
        {
            self.set_aside
                .insert(record.header().id(), stated.change.ty.major);
        }
    }

    /// What the index holds of each entry where that changed since the last
    /// call.
    pub fn marks(&mut self) -> Vec<(EntryId, Option<Mark>)> {
        std::mem::take(&mut self.touched)
            .into_iter()
            .map(|id| {
                let mark = if self.by_entry.contains_key(&id) {
                    Some(Mark::Whole)
                } else {
                    self.witnesses.contains_key(&id).then_some(Mark::Witness)
                };
                (id, mark)
            })
            .collect()
    }

    /// What the index holds, whole, for a journal that holds no marks.
    pub fn all_marks(&mut self) -> Vec<(EntryId, Option<Mark>)> {
        self.touched = self
            .by_entry
            .keys()
            .chain(self.witnesses.keys())
            .copied()
            .collect();
        self.marks()
    }

    /// Notes that everything restored so far is what the journal's marks say.
    pub fn restored(&mut self) {
        self.touched.clear();
    }

    /// Takes one entry of a stored index back in. `held` are the entries that
    /// were held whole, and `past` leaves out those that moved since.
    pub fn restore<J: Journal>(
        &mut self,
        root: Root,
        record: &Record,
        mark: Mark,
        held: &BTreeMap<EntryId, Mark>,
        past: &Past<'_, J>,
    ) -> Result<(), JournalError> {
        let id = record.header().id();
        let Some(stated) = Stated::of(root, record) else {
            return Err(JournalError(format!(
                "its notes name {id} as a change, and it is none"
            )));
        };
        let is_whole = |id: &EntryId| held.get(id) == Some(&Mark::Whole);
        let mut on_disk = BTreeSet::new();
        let mut folded = mark == Mark::Witness;
        for named in stated.names() {
            if !is_whole(&named)
                && let Some((source, accepted)) = past.change(&named)?
                && source.key == stated.key
            {
                folded = true;
                if accepted && !past.moving.contains(&named) {
                    on_disk.insert(named);
                }
            }
        }
        if mark == Mark::Whole {
            self.insert(id, &stated, &on_disk);
        } else {
            self.witness(id, &stated, is_whole);
        }
        if let Some(state) = self.subjects.get_mut(&stated.key) {
            state.folded |= folded;
        }
        Ok(())
    }

    /// Takes in the names an entry on the disk made of entries in memory.
    fn witness(&mut self, id: EntryId, stated: &Stated, is_whole: impl Fn(&EntryId) -> bool) {
        let key = self.key(&stated.key);
        let state = self.subjects.entry(key).or_default();
        let (major, migrated) = (stated.change.ty.major, stated.migrated);
        let mut names = Vec::new();
        match &stated.change.edit {
            Edit::Fields(edits) => {
                for edit in edits.edits() {
                    let scope = Scope::Field((*edit.field).into());
                    names.extend(edit.seen.entries().iter().map(|id| (*id, scope.clone())));
                }
            }
            Edit::Remove(seen) => {
                names.extend(seen.entries().iter().map(|id| (*id, Scope::Subject)));
            }
        }
        names.retain(|(named, _)| is_whole(named));
        self.witnesses.insert(id, names.len());
        for (named, scope) in names {
            if let Some(names) = state.named.or_default(&named) {
                names.insert((scope.clone(), id, major, migrated), ());
            }
            let fields = wrote(&self.by_entry, &named, &stated.key);
            state.settle(&named, &scope, fields);
        }
    }

    fn forget(&mut self, id: &EntryId) {
        self.set_aside.remove(id);
        let Some(contribution) = self.by_entry.remove(id) else {
            return;
        };
        self.touched.insert(*id);
        let Some(state) = self.subjects.get_mut(&contribution.key) else {
            return;
        };
        for field in &contribution.fields {
            if let Some(held) = state.fields.get_mut(field) {
                held.writes.remove(id);
                if held.writes.is_empty() {
                    state.fields.remove(field);
                }
            }
        }
        if contribution.removal {
            state.removals.remove(id);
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
        if state.is_empty() && state.named.is_empty() {
            self.subjects.remove(&contribution.key);
        }
    }

    /// The height a writer states for `field`, or for a removal when there is
    /// none: one more than the greatest height among the entries it names.
    /// Deletes and removals count. A named entry this node does not hold in
    /// full, or that did not touch the field, has no height here.
    pub fn height_above<J: Journal>(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
        field: Option<&str>,
        named: &Seen,
        past: &Past<'_, J>,
    ) -> Result<Height, JournalError> {
        let key = SubjectKey::new(root, ty, subject);
        let Some(state) = self.subjects.get(&key) else {
            return Ok(Height::FIRST);
        };
        let mut heights = Vec::new();
        for id in named.entries() {
            if self.by_entry.contains_key(id) || !state.folded {
                heights.extend(
                    state
                        .fields
                        .iter()
                        .filter(|(name, _)| field.is_none_or(|field| &***name == field))
                        .map(|(_, held)| &held.writes)
                        .chain([&state.removals])
                        .filter_map(|writes| writes.get(id).map(|write| write.height)),
                );
            } else if let Some((stated, true)) = past.change(id)?
                && stated.key == key
            {
                heights.extend(stated.heights(field));
            }
        }
        Ok(Height::above(heights))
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

    /// Every subject the node holds an accepted change of under `root`,
    /// removed ones included, ordered by type. The major in a type is 0.
    pub fn subjects(&self, root: Root) -> impl Iterator<Item = (&TypeName, &Subject)> {
        self.subjects
            .iter()
            .filter(move |(key, state)| key.root == root && !state.is_empty())
            .map(|(key, _)| (&key.ty, &key.subject))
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
            .map(|(id, by)| (&by.at, *id))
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
            .flat_map(|held| held.writes.iter())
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

/// `name` as `texts` holds it.
fn text(texts: &mut BTreeSet<Arc<str>>, name: &str) -> Arc<str> {
    if let Some(held) = texts.get(name) {
        return Arc::clone(held);
    }
    let name: Arc<str> = name.into();
    texts.insert(Arc::clone(&name));
    name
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
        .filter(|held| *held.key == *key)
        .map_or(&[], |held| &held.fields)
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use myko_entry::{
        ActsBy, Authority, Change, FieldEdit, FieldEdits, Group, Keypair, ListVersion, MigrationId,
        NodeId, Opens, Payload, Place, Placed, PrincipalId, RuleSet, Salt, Signer as _, Starts,
        Unsigned, Unverified, WallTime,
    };

    use myko_journal::MemoryJournal;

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
            ty: TypeName::new("state-check", "Note", major),
            subject: Subject::Entity(subject.into()),
            edit,
            authority: Authority::Relaxed,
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

    /// The rule itself, over every write: what takes part at `at` and no
    /// name replaces there is current.
    fn by_the_rule(state: &SubjectState, field: &str, at: At<'_>) -> Vec<EntryId> {
        let writes = state.fields.get(field).into_iter();
        let mut current: Vec<_> = writes
            .flat_map(|held| held.writes.iter())
            .chain(state.removals.iter())
            .filter(|(id, write)| {
                at.takes(write.major, write.migrated)
                    && !state.replaced(id, write.major, Some(field), at)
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

    /// The entries that are accepted now.
    struct Accepted(Root, BTreeSet<EntryId>);

    impl Judges for Accepted {
        fn root_of(&self, _: &ChainId) -> Option<Root> {
            Some(self.0)
        }

        fn accepts(&self, record: &Record) -> bool {
            self.1.contains(&record.header().id())
        }
    }

    /// Every answer the state gives of both subjects at every level.
    fn answers<J: Journal>(
        state: &State,
        root: Root,
        entries: &[Record],
        past: &Past<'_, J>,
    ) -> Outcome<Vec<String>> {
        let mut answers = vec![format!(
            "{:?} {:?}",
            state.subjects(root).collect::<Vec<_>>(),
            state.migrations(root)
        )];
        for major in 1..=3 {
            answers.push(format!(
                "{:?}",
                state.of_migration(root, "state-check", major)
            ));
        }
        let ty = TypeName::new("state-check", "Note", 1);
        for subject in ["one", "other"] {
            let subject = Subject::Entity(subject.into());
            answers.push(format!(
                "{:?}",
                state.fields_of(root, &ty, &subject).collect::<Vec<_>>()
            ));
            for one in entries.iter().step_by(7) {
                let seen = Seen::new(vec![one.header().id()]);
                for field in [None, Some("a"), Some("b"), Some("c")] {
                    let height = state.height_above(root, &ty, &subject, field, &seen, past)?;
                    answers.push(format!("{height:?}"));
                }
            }
            for (level, published) in &levels() {
                let at = At {
                    level: *level,
                    published,
                };
                answers.push(format!(
                    "{:?} {:?}",
                    state.fields(root, &ty, &subject, at).collect::<Vec<_>>(),
                    state.seen_by_removal(root, &ty, &subject, at)
                ));
                for field in FIELDS {
                    answers.push(format!(
                        "{:?}",
                        state.current(root, &ty, &subject, field, at)
                    ));
                }
                for to in 1..=3 {
                    answers.push(format!(
                        "{:?}",
                        state.unmigrated(root, "state-check", at, to)
                    ));
                }
            }
        }
        Ok(answers)
    }

    fn setting(name: &str, default: u64) -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    }

    /// Changes to two subjects by writers that name what they see, or
    /// anything.
    fn written(draws: &mut Draws, seed: u64, root: Root) -> Outcome<Vec<Record>> {
        // A third of the histories have migrations, and a third one major.
        let majors = draws.below(3)?.saturating_add(1);
        let migrates = draws.below(3)? == 0;
        // Real writers name what they see as current.
        let follows = draws.below(4)? > 0;
        let mut entries: Vec<Record> = Vec::new();
        let mut written = State::default();
        for number in 0..30_u8 {
            let mut salt = [0; 32];
            salt[0] = number;
            salt[1..9].copy_from_slice(&seed.to_be_bytes());
            let unheld = EntryId::parse(&format!("entry-blake3:{}", "0".repeat(64)))?;
            let subject = if draws.below(8)? == 0 { "other" } else { "one" };
            let major = u32::try_from(draws.below(majors)?)?.saturating_add(1);
            let published = BTreeSet::from([major]);
            let at = At {
                level: major,
                published: &published,
            };
            let ty = TypeName::new("state-check", "Note", major);
            let named = Subject::Entity(subject.into());
            let edit = if draws.below(8)? == 0 {
                Edit::Remove(if follows {
                    written.seen_by_removal(root, &ty, &named, at)
                } else {
                    draws.seen(&entries, unheld)?
                })
            } else {
                let mut edits = Vec::new();
                for field in FIELDS {
                    if draws.below(2)? == 0 {
                        edits.push(FieldEdit {
                            field: field.into(),
                            value: (draws.below(4)? > 0).then(|| Payload::new(vec![number])),
                            seen: if follows && draws.below(10)? > 0 {
                                let current = written.current(root, &ty, &named, field, at);
                                let current = current.into_iter().flatten();
                                Seen::new(current.map(|one| one.entry).collect())
                                    .at(Height::above([Height::FIRST]))
                            } else {
                                draws.seen(&entries, unheld)?
                            },
                        });
                    }
                }
                FieldEdits::new(edits).map_or_else(|| Edit::Remove(Seen::default()), Edit::Fields)
            };
            let is_migration = migrates && draws.below(4)? == 0;
            let made = record(root, subject, edit, salt, major, is_migration)?;
            if let Some(stated) = Stated::of(root, &made) {
                written.insert(made.header().id(), &stated, &BTreeSet::new());
            }
            entries.push(made);
        }
        Ok(entries)
    }

    fn stands(verdict: Verdict) -> Standing {
        Standing {
            in_chain: true,
            verdict,
            provisional: false,
            lacks: None,
        }
    }

    /// The state that a start makes from its marks.
    fn made_again<'a>(
        root: Root,
        marks: &BTreeMap<EntryId, Mark>,
        held: impl Iterator<Item = &'a Record>,
        past: &Past<'_, MemoryJournal>,
    ) -> Outcome<State> {
        let mut state = State::default();
        for (id, mark) in marks {
            let record = past.journal.entry(id)?.ok_or("a mark of nothing")?;
            state.restore(root, &record, *mark, marks, past)?;
        }
        state.restored();
        for record in held {
            state.put_aside(root, record, &stands(Verdict::Held));
        }
        Ok(state)
    }

    /// One random history of one state that leaves entries on the disk, next
    /// to one that keeps all of them. Now and then the first is made again
    /// from its marks, some of them with the last batch not taken in yet.
    /// Returns how often an entry lay on the disk, and how often a subject
    /// was read back.
    fn compare(seed: u64) -> Outcome<(usize, usize)> {
        let owner = PrincipalId::parse(&format!("principal-blake3:{}", "0".repeat(64)))?;
        let root = Root::Principal(owner);
        let mut draws = Draws(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let entries = written(&mut draws, seed, root)?;
        let mut journal = MemoryJournal::new();
        let mut judges = Accepted(root, BTreeSet::new());
        let mut state = State::default();
        let mut whole = State::default();
        let mut marks: BTreeMap<EntryId, Mark> = BTreeMap::new();
        let (mut on_disk, mut read_back) = (0_usize, 0_usize);
        let mut shelves: BTreeMap<EntryId, Shelf> = BTreeMap::new();
        for step in 0..70 {
            let mut batch: BTreeMap<EntryId, (Record, bool)> = BTreeMap::new();
            for _ in 0..=draws.below(3)? {
                // Mostly in the order they were written, then any of them.
                let index = if step < 40 && draws.below(4)? > 0 {
                    shelves.len().min(entries.len().saturating_sub(1))
                } else {
                    draws.below(entries.len())?
                };
                let mut moved = entries.get(index).ok_or("no entry")?.clone();
                let id = moved.header().id();
                if draws.below(5)? == 0 {
                    moved.shelf = Shelf::Held;
                }
                // A node hands over only what changed shelf.
                if batch.contains_key(&id) || shelves.get(&id) == Some(&moved.shelf) {
                    continue;
                }
                let was = shelves.insert(id, moved.shelf) == Some(Shelf::Accepted);
                batch.insert(id, (moved, was));
            }
            let moving: Vec<Moving> = batch
                .into_values()
                .map(|(record, was_accepted)| Moving {
                    root,
                    standing: stands(if record.shelf == Shelf::Held {
                        Verdict::Held
                    } else {
                        Verdict::Accepted
                    }),
                    record,
                    was_accepted,
                })
                .collect();
            // The marks of a commit are those of the state before it.
            for (id, mark) in state.marks() {
                match mark {
                    Some(mark) => marks.insert(id, mark),
                    None => marks.remove(&id),
                };
            }
            for one in &moving {
                let id = one.record.header().id();
                if one.record.shelf == Shelf::Accepted {
                    judges.1.insert(id);
                } else {
                    judges.1.remove(&id);
                }
            }
            journal.commit(moving.iter().map(|one| one.record.clone()).collect())?;
            if draws.below(6)? == 0 {
                let ids = moving.iter().map(|one| one.record.header().id()).collect();
                let past = Past::new(&journal, &judges, ids);
                let held = entries
                    .iter()
                    .filter(|one| shelves.get(&one.header().id()) == Some(&Shelf::Held));
                state = made_again(root, &marks, held, &past)?;
            }
            let folded = |state: &State| state.subjects.values().filter(|one| one.folded).count();
            let before = folded(&state);
            {
                let past = Past::new(&journal, &judges, BTreeSet::new());
                let mut trial = state.clone();
                for one in moving.iter().filter(|one| one.was_accepted) {
                    if let Some(stated) = Stated::of(root, &one.record) {
                        trial.read_back(&stated.key, &past, &mut Vec::new())?;
                    }
                }
                read_back = read_back.saturating_add(before.saturating_sub(folded(&trial)));
            }
            state.index(&moving, &journal, &judges)?;
            on_disk = on_disk.saturating_add(judges.1.len().saturating_sub(state.by_entry.len()));
            let past = Past::new(&journal, &judges, BTreeSet::new());
            for one in &moving {
                whole.index_one(one, &past, &mut Vec::new())?;
            }
            let (partial, kept) = (
                answers(&state, root, &entries, &past)?,
                answers(&whole, root, &entries, &past)?,
            );
            if let Some((partial, kept)) = partial.iter().zip(&kept).find(|(one, two)| one != two) {
                return Err(format!(
                    "seed {seed}, step {step}\n  folded {partial}\n  whole  {kept}"
                )
                .into());
            }
        }
        Ok((on_disk, read_back))
    }

    /// A state that leaves entries on the disk answers as one that keeps all
    /// of them, whatever arrives late, leaves, comes back or stops the node.
    #[test]
    fn what_is_on_the_disk_changes_no_answer() -> Outcome {
        let (mut on_disk, mut read_back) = (0_usize, 0_usize);
        let from = setting("MYKO_STATE_FROM", 0);
        for seed in from..from.saturating_add(setting("MYKO_STATE_HISTORIES", 300)) {
            let counted = compare(seed)?;
            on_disk = on_disk.saturating_add(counted.0);
            read_back = read_back.saturating_add(counted.1);
        }
        println!("on the disk {on_disk}, subjects read back {read_back}");
        assert!(on_disk > 0 && read_back > 0);
        Ok(())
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
                entries.push(record(root, subject, edit, salt, major, migrated)?);
            }
            let mut state = State::default();
            let (journal, judges) = (MemoryJournal::new(), Accepted(root, BTreeSet::new()));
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
                let past = Past::new(&journal, &judges, BTreeSet::new());
                state.index_one(
                    &Moving {
                        root,
                        record: moved,
                        standing,
                        was_accepted: false,
                    },
                    &past,
                    &mut Vec::new(),
                )?;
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
