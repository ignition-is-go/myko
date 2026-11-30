//! Current state of every entity and edge a node holds, derived from entries.
//!
//! The store reads entry headers only. A value stays the bytes it arrived as
//! until an application asks for a type's rows, and only that type's values
//! are then decoded.

use std::{
    any::Any,
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Debug,
    sync::Arc,
};

use hyphae::{CellImmutable, CellMap, MapDiff};
use myko_items::edge::{EdgeRow, MykoEdge};
use serde::de::DeserializeOwned;

use crate::{
    EventId, LogPosition,
    entry::{
        Change, EdgeRef, EntityRef, Entry, EntryDraft, EntryId, MadeFor, Payload, Subject, TypeName,
    },
};

mod walk;

pub use walk::TailEntry;
use walk::TrackedWalks;

/// An entry together with where this node's journal holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldEntry {
    pub position: LogPosition,
    pub entry: Entry,
}

/// Says whom this node acts for, from what it holds.
///
/// It is asked while the node's state is held, once per commit, so a
/// command's entries name the slip the node carried when it committed.
pub trait ActingFor: Send + Sync + 'static {
    fn made_for(&self, held: &EntityStore) -> MadeFor;
}

/// What the store keeps of an entry it holds: enough to order it, to name it,
/// and to find it in the journal. The value stays in the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryHeader {
    pub position: LogPosition,
    /// The entry's place among the entries of the event journaled at
    /// `position`, so reading it back never searches the event.
    pub slot: u32,
    pub id: EntryId,
    pub height: u64,
    pub kind: ChangeKind,
}

/// What an entry did, without its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Set,
    Removed,
}

impl From<&Change> for ChangeKind {
    fn from(change: &Change) -> Self {
        match change {
            Change::Set { .. } => Self::Set,
            Change::Removed => Self::Removed,
        }
    }
}

/// Entities and edges converged from the entries a node holds.
///
/// A subject's state is its held entry of greatest `(height, id)`. The order
/// is total and does not depend on arrival, so two nodes holding the same
/// entries agree whatever order, batching, or repetition delivered them.
///
/// Only the deciding entry of a subject keeps its value in memory. Every
/// other held entry is a header, and its value is read from the journal.
#[derive(Default)]
pub struct EntityStore {
    current: HashMap<Subject, Entry>,
    history: HashMap<Subject, Vec<EntryHeader>>,
    held: HashSet<EntryId>,
    out: Adjacency,
    into: Adjacency,
    /// Every edge this node holds an entry about, removed ones included, by
    /// the entity it leads from.
    ever: Adjacency,
    walks: TrackedWalks,
    rows: Watched<Arc<str>>,
    edge_rows: Watched<EdgeRowKey>,
}

/// The entities at the far end of the edges at one entity, by edge type.
type Adjacency = HashMap<EntityRef, HashMap<TypeName, BTreeSet<EntityRef>>>;

/// The typed rows applications opened, by entity or edge type.
type Watched<K> = HashMap<TypeName, Vec<Arc<dyn TypedRows<K>>>>;

/// The key of an edge row within its edge type: the ids of its two ends.
pub type EdgeRowKey = (Arc<str>, Arc<str>);

fn join(adjacency: &mut Adjacency, near: &EntityRef, edge: &TypeName, far: &EntityRef) {
    adjacency
        .entry(near.clone())
        .or_default()
        .entry(edge.clone())
        .or_default()
        .insert(far.clone());
}

fn part(adjacency: &mut Adjacency, near: &EntityRef, edge: &TypeName, far: &EntityRef) {
    let Some(edges) = adjacency.get_mut(near) else {
        return;
    };
    if let Some(reached) = edges.get_mut(edge) {
        reached.remove(far);
        if reached.is_empty() {
            edges.remove(edge);
        }
    }
    if edges.is_empty() {
        adjacency.remove(near);
    }
}

fn across<'a>(
    adjacency: &'a Adjacency,
    near: &EntityRef,
) -> impl Iterator<Item = (&'a TypeName, &'a EntityRef)> {
    adjacency
        .get(near)
        .into_iter()
        .flatten()
        .flat_map(|(edge, reached)| reached.iter().map(move |far| (edge, far)))
}

/// Row changes one event made, one batch per entity type and per edge type,
/// not yet shown to the applications watching those rows.
///
/// A subscriber may read the node from inside its notification, so whoever
/// holds the store publishes only after letting go of it.
#[must_use = "rows change only when the updates are published"]
#[derive(Default)]
pub struct RowUpdates {
    entities: Vec<TypeUpdate<Arc<str>>>,
    edges: Vec<TypeUpdate<EdgeRowKey>>,
}

struct TypeUpdate<K> {
    ty: TypeName,
    rows: Vec<Arc<dyn TypedRows<K>>>,
    changes: Vec<RowChange<K>>,
}

impl<K> TypeUpdate<K> {
    fn publish(self) {
        for rows in &self.rows {
            rows.publish(&self.ty, &self.changes);
        }
    }

    fn per_type(watched: &Watched<K>, changes: HashMap<&TypeName, Vec<RowChange<K>>>) -> Vec<Self> {
        changes
            .into_iter()
            .filter_map(|(ty, changes)| {
                Some(Self {
                    ty: ty.clone(),
                    rows: watched.get(ty)?.clone(),
                    changes,
                })
            })
            .collect()
    }
}

impl RowUpdates {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.edges.is_empty()
    }

    /// Moves every watched row to its new value, one batch per type.
    ///
    /// Entities move before edges, so a view that joins through an edge sees
    /// both ends of a new edge by the time the edge's row appears.
    pub fn publish(self) {
        self.entities.into_iter().for_each(TypeUpdate::publish);
        self.edges.into_iter().for_each(TypeUpdate::publish);
    }
}

impl EntityStore {
    /// Holds entries copied from another node, journaled here at `position`.
    ///
    /// Entries already held are skipped, so a repeated or overlapping delivery
    /// changes nothing. The entries that change a subject's state are
    /// returned as one batch of row changes per type.
    pub fn apply(&mut self, position: LogPosition, entries: &[Entry]) -> RowUpdates {
        let mut changed = BTreeSet::new();
        for (slot, entry) in (0_u32..).zip(entries) {
            self.hold(position, slot, entry.clone(), &mut changed);
        }
        self.updates(&changed)
    }

    /// Holds the entries of this node's own commit `group`, made for
    /// `made_for`.
    ///
    /// Each draft becomes an entry one higher than its subject's state here,
    /// which is what makes a later write outrank everything its writer held.
    pub fn write(
        &mut self,
        group: EventId,
        made_for: &MadeFor,
        drafts: &[EntryDraft],
    ) -> RowUpdates {
        let mut changed = BTreeSet::new();
        for (index, draft) in (0_u32..).zip(drafts) {
            let height = self
                .current
                .get(&draft.subject)
                .map_or(0, |current| current.height)
                .saturating_add(1);
            let entry = Entry {
                id: EntryId {
                    node: group.node_id,
                    sequence: group.sequence,
                    index,
                },
                group,
                height,
                made_for: made_for.clone(),
                subject: draft.subject.clone(),
                change: draft.change.clone(),
            };
            self.hold(group.sequence, index, entry, &mut changed);
        }
        self.updates(&changed)
    }

    fn hold(
        &mut self,
        position: LogPosition,
        slot: u32,
        entry: Entry,
        changed: &mut BTreeSet<Subject>,
    ) {
        if !self.held.insert(entry.id) {
            return;
        }
        let history = self.history.entry(entry.subject.clone()).or_default();
        if history.is_empty()
            && let Subject::Edge(edge) = &entry.subject
        {
            join(&mut self.ever, &edge.from, &edge.ty, &edge.to);
        }
        history.push(EntryHeader {
            position,
            slot,
            id: entry.id,
            height: entry.height,
            kind: ChangeKind::from(&entry.change),
        });
        let wins = self
            .current
            .get(&entry.subject)
            .is_none_or(|current| entry.rank() > current.rank());
        if wins {
            changed.insert(entry.subject.clone());
            self.current.insert(entry.subject.clone(), entry);
        }
    }

    fn updates(&mut self, changed: &BTreeSet<Subject>) -> RowUpdates {
        let mut entities: HashMap<&TypeName, Vec<RowChange<Arc<str>>>> = HashMap::new();
        let mut edges: HashMap<&TypeName, Vec<RowChange<EdgeRowKey>>> = HashMap::new();
        for subject in changed {
            let Some(entry) = self.current.get(subject) else {
                continue;
            };
            match subject {
                Subject::Edge(edge) => {
                    match entry.change {
                        Change::Set { .. } => {
                            join(&mut self.out, &edge.from, &edge.ty, &edge.to);
                            join(&mut self.into, &edge.to, &edge.ty, &edge.from);
                            self.walks.joined(edge, &self.out);
                        }
                        Change::Removed => {
                            part(&mut self.out, &edge.from, &edge.ty, &edge.to);
                            part(&mut self.into, &edge.to, &edge.ty, &edge.from);
                            self.walks.parted(edge);
                        }
                    }
                    if self.edge_rows.contains_key(&edge.ty) {
                        edges.entry(&edge.ty).or_default().push((
                            (edge.from.id.clone(), edge.to.id.clone()),
                            set_payload(entry).cloned(),
                        ));
                    }
                }
                Subject::Entity(entity) if self.rows.contains_key(&entity.ty) => {
                    entities
                        .entry(&entity.ty)
                        .or_default()
                        .push((entity.id.clone(), set_payload(entry).cloned()));
                }
                Subject::Entity(_) => {}
            }
        }
        RowUpdates {
            entities: TypeUpdate::per_type(&self.rows, entities),
            edges: TypeUpdate::per_type(&self.edge_rows, edges),
        }
    }

    /// Returns the entry that decides a subject's state, a removal included.
    #[must_use]
    pub fn current(&self, subject: &Subject) -> Option<&Entry> {
        self.current.get(subject)
    }

    /// Returns the header of every held entry about a subject, in the order
    /// this node's journal holds them.
    #[must_use]
    pub fn history(&self, subject: &Subject) -> &[EntryHeader] {
        self.history.get(subject).map_or(&[], Vec::as_slice)
    }

    /// Returns whether this node already holds an entry.
    #[must_use]
    pub fn holds(&self, id: &EntryId) -> bool {
        self.held.contains(id)
    }

    /// Returns every subject this node holds an entry about.
    pub fn subjects(&self) -> impl Iterator<Item = &Subject> {
        self.current.keys()
    }

    /// Returns the entities that edges of one type currently lead to from
    /// `from`, in a stable order.
    pub fn reached_from(
        &self,
        from: &EntityRef,
        edge: &TypeName,
    ) -> impl Iterator<Item = &EntityRef> {
        self.out
            .get(from)
            .and_then(|edges| edges.get(edge))
            .into_iter()
            .flatten()
    }

    /// Returns the entities that edges of one type currently lead from to
    /// reach `to`, in a stable order.
    pub fn reaching(&self, to: &EntityRef, edge: &TypeName) -> impl Iterator<Item = &EntityRef> {
        self.into
            .get(to)
            .and_then(|edges| edges.get(edge))
            .into_iter()
            .flatten()
    }

    /// Returns every edge that currently leads from an entity.
    pub fn edges_from(&self, from: &EntityRef) -> impl Iterator<Item = EdgeRef> {
        across(&self.out, from).map(|(ty, to)| EdgeRef {
            ty: ty.clone(),
            from: from.clone(),
            to: to.clone(),
        })
    }

    /// Returns every edge that currently leads to an entity.
    pub fn edges_into(&self, to: &EntityRef) -> impl Iterator<Item = EdgeRef> {
        across(&self.into, to).map(|(ty, from)| EdgeRef {
            ty: ty.clone(),
            from: from.clone(),
            to: to.clone(),
        })
    }

    /// Returns the live rows of one entity type, decoded as `T` and keyed by
    /// entity id.
    ///
    /// The first call for a type decodes the entities already held. From then
    /// on each change to that type is decoded once as it is applied. An entity
    /// whose value does not decode as `T` has no row; its entries are still
    /// held and copied.
    pub fn rows<T>(&mut self, ty: &TypeName) -> CellMap<Arc<str>, Arc<T>, CellImmutable>
    where
        T: DeserializeOwned + Debug + PartialEq + Send + Sync + 'static,
    {
        let existing = self.rows.get(ty).and_then(|rows| {
            rows.iter()
                .find_map(|rows| rows.as_any().downcast_ref::<Rows<T>>())
        });
        if let Some(existing) = existing {
            return existing.0.clone().lock();
        }
        let rows = Rows::<T>(CellMap::new());
        let held = self
            .current
            .iter()
            .filter_map(|(subject, entry)| match subject {
                Subject::Entity(entity) if &entity.ty == ty => {
                    Some((entity.id.clone(), set_payload(entry).cloned()))
                }
                Subject::Entity(_) | Subject::Edge(_) => None,
            })
            .collect::<Vec<_>>();
        rows.publish(ty, &held);
        let map = rows.0.clone().lock();
        self.rows
            .entry(ty.clone())
            .or_default()
            .push(Arc::new(rows));
        map
    }

    /// Returns the live rows of one edge type, keyed by the ids of both ends.
    ///
    /// The first call for a type builds the rows of the edges already held.
    /// From then on each change to an edge of that type moves one row. An
    /// edge whose value does not decode as `E` has no row; its entries are
    /// still held and copied.
    pub fn edge_rows<E: MykoEdge>(
        &mut self,
    ) -> CellMap<EdgeRowKey, Arc<EdgeRow<E>>, CellImmutable> {
        let existing = self.edge_rows.get(&E::TYPE).and_then(|rows| {
            rows.iter()
                .find_map(|rows| rows.as_any().downcast_ref::<EdgeRows<E>>())
        });
        if let Some(existing) = existing {
            return existing.0.clone().lock();
        }
        let rows = EdgeRows::<E>(CellMap::new());
        let held = self
            .current
            .iter()
            .filter_map(|(subject, entry)| match subject {
                Subject::Edge(edge) if edge.ty == E::TYPE => Some((
                    (edge.from.id.clone(), edge.to.id.clone()),
                    set_payload(entry).cloned(),
                )),
                Subject::Entity(_) | Subject::Edge(_) => None,
            })
            .collect::<Vec<_>>();
        rows.publish(&E::TYPE, &held);
        let map = rows.0.clone().lock();
        self.edge_rows
            .entry(E::TYPE)
            .or_default()
            .push(Arc::new(rows));
        map
    }
}

const fn set_payload(entry: &Entry) -> Option<&Payload> {
    match &entry.change {
        Change::Set { payload } => Some(payload),
        Change::Removed => None,
    }
}

/// A row's key and its new value, or `None` when it has no value.
type RowChange<K> = (K, Option<Payload>);

/// Rows of one type, behind the decoding the store itself never does.
trait TypedRows<K>: Send + Sync {
    fn as_any(&self) -> &dyn Any;

    /// Moves each row to its new value, or to no row, as one batch.
    fn publish(&self, ty: &TypeName, changes: &[RowChange<K>]);
}

struct Rows<T: Debug + PartialEq + Send + Sync + 'static>(CellMap<Arc<str>, Arc<T>>);

impl<T> TypedRows<Arc<str>> for Rows<T>
where
    T: DeserializeOwned + Debug + PartialEq + Send + Sync + 'static,
{
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn publish(&self, ty: &TypeName, changes: &[RowChange<Arc<str>>]) {
        move_rows(&self.0, changes, |id, payload| {
            serde_json::from_slice::<T>(payload.as_bytes())
                .inspect_err(|error| {
                    tracing::warn!(%ty, %id, %error, "entity value does not decode; it has no row");
                })
                .ok()
        });
    }
}

struct EdgeRows<E: MykoEdge>(CellMap<EdgeRowKey, Arc<EdgeRow<E>>>);

impl<E: MykoEdge> TypedRows<EdgeRowKey> for EdgeRows<E> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn publish(&self, ty: &TypeName, changes: &[RowChange<EdgeRowKey>]) {
        move_rows(&self.0, changes, |(from, to), payload| {
            E::from_payload(payload)
                .inspect_err(|error| {
                    tracing::warn!(%ty, %from, %to, %error, "edge value does not decode; it has no row");
                })
                .ok()
                .map(|payload| EdgeRow::new(from, to, payload))
        });
    }
}

fn move_rows<K, V>(
    rows: &CellMap<K, Arc<V>>,
    changes: &[RowChange<K>],
    decode: impl Fn(&K, &Payload) -> Option<V>,
) where
    K: Clone + Eq + std::hash::Hash + Debug + Send + Sync + 'static,
    V: Debug + PartialEq + Send + Sync + 'static,
{
    let diffs = changes
        .iter()
        .filter_map(|(key, payload)| {
            let value = payload
                .as_ref()
                .and_then(|payload| decode(key, payload))
                .map(Arc::new);
            match (rows.get_value(key), value) {
                (None, None) => None,
                (None, Some(value)) => Some(MapDiff::Insert {
                    key: key.clone(),
                    value,
                }),
                (Some(old_value), None) => Some(MapDiff::Remove {
                    key: key.clone(),
                    old_value,
                }),
                (Some(old_value), Some(new_value)) => {
                    (old_value != new_value).then(|| MapDiff::Update {
                        key: key.clone(),
                        old_value,
                        new_value,
                    })
                }
            }
        })
        .collect::<Vec<_>>();
    if !diffs.is_empty() {
        rows.apply_batch(diffs);
    }
}
