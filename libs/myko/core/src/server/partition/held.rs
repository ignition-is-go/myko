//! What an undo reads of the rows as they are, and what it holds for that.
//!
//! An undo checks rows and then writes. Whatever the check read has to stay as
//! it was until the undo has written, or the undo could remove a row that
//! somebody else wrote meanwhile. So a check reads rows of partitions through
//! [`LiveRows`] and in no other way, and that notes what was read.
//! [`MykoServerContext::hold`] keeps others from writing what was noted.
//!
//! An undo looks once with nothing held, to learn what it reads. It holds that
//! and looks again. When it then reads more, it lets go of everything and
//! holds more. It writes only after a look in which it read nothing that it
//! did not hold.
//!
//! What is on its way to a partition counts as written, see `transit.rs`. It
//! changes memory with the gate of its partition, and with the arrivals when
//! the row is new there. So whoever holds these finds a row either on its way
//! or in memory.
//!
//! The order of the locks is in the one list of them, at
//! [`StoreRegistry::hold_rows`](crate::store::StoreRegistry::hold_rows).
//! Nobody who holds a partition waits for a lock of root that an undo takes
//! before the partitions.

use std::{
    cell::{Ref, RefCell},
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use super::{Item, Leaves, MykoServerContext, Partition, PartitionKey, Partitions, Route};
use crate::{
    graph::{EdgeRegistration, EndPosition, EndpointDeletePolicy, EntityRef},
    server::{
        reaches_access,
        relationship_manager::{Link, Rows, Stored, named},
    },
    store::transactions::TransactionCoordinator,
};

/// What was read in partitions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    /// Rows in every partition.
    every: bool,
    /// Rows in these partitions.
    keys: BTreeSet<PartitionKey>,
    /// Rows of these routed types, and where they are.
    routed: BTreeSet<&'static str>,
    /// That a row is in no partition but its own.
    nowhere_else: bool,
}

impl Reads {
    /// Whether who holds this holds all that `other` read.
    pub(crate) fn covers(&self, other: &Self) -> bool {
        let gates = self.every || !other.every && other.keys.is_subset(&self.keys);
        gates
            && other.routed.is_subset(&self.routed)
            && (self.every || self.nowhere_else || !other.nowhere_else)
    }

    pub(crate) fn add(&mut self, other: &Self) {
        self.every |= other.every;
        self.keys.extend(other.keys.iter().cloned());
        self.routed.extend(&other.routed);
        self.nowhere_else |= other.nowhere_else;
    }
}

/// The rows of root and of every partition with every admitted write.
pub struct LiveRows<'a> {
    server: &'a MykoServerContext,
    partitions: Option<Arc<Partitions>>,
    reads: RefCell<Reads>,
}

impl<'a> LiveRows<'a> {
    pub(crate) fn of(server: &'a MykoServerContext) -> Self {
        Self {
            server,
            partitions: server.partitions(),
            reads: RefCell::default(),
        }
    }

    pub(crate) const fn server(&self) -> &'a MykoServerContext {
        self.server
    }

    /// What was read until now.
    pub(crate) fn reads(&self) -> Ref<'_, Reads> {
        self.reads.borrow()
    }

    /// The partitions, when they keep the rows of `kind`.
    fn partitions_of(&self, kind: &str) -> Option<&Partitions> {
        self.partitions
            .as_deref()
            .filter(|partitions| partitions.is_partitioned(kind))
    }

    fn note_routed(&self, partitions: &Partitions, kind: &str) {
        if let Some((kind, _)) = partitions.placements.get_key_value(kind) {
            self.reads.borrow_mut().routed.insert(kind);
        }
    }

    /// The open partition `key`, whose rows are read next.
    pub(super) fn partition(
        &self,
        partitions: &Partitions,
        key: &PartitionKey,
    ) -> Option<Arc<Partition>> {
        self.reads.borrow_mut().keys.insert(key.clone());
        partitions.get(key)
    }

    /// The other partitions than `key` that have a row with the id of `item`,
    /// and what they have.
    pub(super) fn elsewhere(
        &self,
        partitions: &Partitions,
        key: &PartitionKey,
        item: &Item,
    ) -> Vec<(Arc<Partition>, Item)> {
        self.reads.borrow_mut().nowhere_else = true;
        let mut found = Vec::new();
        for other in partitions.all() {
            if other.key != *key
                && let Some(row) = other.admitted(item)
            {
                self.reads.borrow_mut().keys.insert(other.key.clone());
                found.push((other, row));
            }
        }
        found
    }

    /// The partition that a routed row is in, or that its route names.
    pub(super) fn home(&self, partitions: &Partitions, item: &Item) -> Option<Arc<Partition>> {
        let kind = item.entity_type();
        self.note_routed(partitions, kind);
        let key = partitions
            .placement(kind, &item.id())
            .or_else(|| partitions.home_of(item.as_ref()))?;
        self.partition(partitions, &key)
    }

    /// The latest admitted value of the row that `last` was a value of, where
    /// it lives now by what `last` says.
    ///
    /// # Errors
    /// Says why it cannot be read. The row is then not known to be absent.
    pub(crate) fn row(&self, last: &Item) -> Result<Option<Item>, String> {
        let (kind, id) = (last.entity_type(), last.id());
        if self.server.exists_unloaded(kind, &id) {
            return Err(format!(
                "{kind}:{id} cannot be read: this server did not load it"
            ));
        }
        let Some(partitions) = self.partitions_of(kind) else {
            return Ok(self
                .server
                .registry
                .get(kind)
                .and_then(|store| store.get_value(&id)));
        };
        if let Some(placements) = partitions.placements.get(kind) {
            self.note_routed(partitions, kind);
            return Ok(placements
                .rows
                .get(&id)
                .and_then(|placed| placed.value().row().cloned()));
        }
        let key = partitions
            .key_of(last)
            .ok_or_else(|| format!("{kind}:{id} cannot be read: it names no partition"))?;
        // An edge without an end waits outside its partition.
        let waiting = || partitions.waiting.get(kind, &id);
        self.partition(partitions, &key)
            .map(|partition| partition.admitted(last).or_else(waiting))
            .ok_or_else(|| format!("{kind}:{id} cannot be read: partition {key} is not open"))
    }

    /// The row `id` of `kind` that `near` can name, with every admitted write:
    /// a shared row, or a row of the partition that `near` lives in. A
    /// deletion looks no further, and neither does a start.
    pub(crate) fn beside(&self, near: &Item, kind: &str, id: &Arc<str>) -> Option<Item> {
        self.found(kind, id, |partitions| {
            let around = self.around(partitions, near);
            around.iter().find_map(|open| open.row(kind, id))
        })
    }

    /// The row `id` of `kind` wherever it lives, with every admitted write. A
    /// row can name a row of another partition, and a start looks that far for
    /// it. That no partition has the row is not held, so the caller refuses
    /// then.
    pub(crate) fn anywhere(&self, kind: &str, id: &Arc<str>) -> Option<Item> {
        self.found(kind, id, |partitions| {
            let open = partitions.all();
            let mut found = open
                .iter()
                .filter_map(|open| Some((open, open.row(kind, id)?)));
            let (home, row) = found.next()?;
            self.reads.borrow_mut().keys.insert(home.key.clone());
            Some(row)
        })
    }

    /// The row of a shared or a routed type, or what `keyed` finds in the
    /// partitions.
    fn found(
        &self,
        kind: &str,
        id: &Arc<str>,
        keyed: impl FnOnce(&Partitions) -> Option<Item>,
    ) -> Option<Item> {
        let Some(partitions) = self.partitions_of(kind) else {
            let store = self.server.registry.get(kind)?;
            return store.get_value(id);
        };
        if let Some(placements) = partitions.placements.get(kind) {
            self.note_routed(partitions, kind);
            let placed = placements.rows.get(id)?;
            return placed.value().row().cloned();
        }
        keyed(partitions)
    }

    /// The open partitions whose rows can name `target`: its own when it lives
    /// in one, and every one when it is shared.
    fn around(&self, partitions: &Partitions, target: &Item) -> Vec<Arc<Partition>> {
        if !partitions.is_partitioned(target.entity_type()) {
            self.reads.borrow_mut().every = true;
            return partitions.all();
        }
        let home = partitions.key_of(target).map_or_else(
            || self.home(partitions, target),
            |key| self.partition(partitions, &key),
        );
        home.into_iter().collect()
    }

    /// The admitted rows that name one of `targets`, which are of one type,
    /// through `link`. It reads the relation index of each store and what is
    /// on its way, not every row. A routed type has no index by what its rows
    /// name, so all of its rows are read.
    ///
    /// A deletion looks in the partition of a target, and so does this. With
    /// `anywhere` it looks in every partition, as a start does for what a row
    /// belongs to.
    pub(crate) fn naming(&self, link: &Link, targets: &[Item], anywhere: bool) -> Vec<Item> {
        let Some(partitions) = self.partitions_of(link.kind) else {
            return Stored(self.server).naming(link, targets);
        };
        if let Some(placements) = partitions.placements.get(link.kind) {
            self.note_routed(partitions, link.kind);
            let named = named(targets);
            let rows = placements.rows.iter();
            return rows
                .filter_map(|placed| placed.value().row().cloned())
                .filter(|row| link.names_any(row.as_ref(), &named))
                .collect();
        }
        let is_shared = |target: &Item| !partitions.is_partitioned(target.entity_type());
        if anywhere || targets.first().is_some_and(is_shared) {
            self.reads.borrow_mut().every = true;
            let open = partitions.all();
            return open
                .iter()
                .flat_map(|open| open.naming(link, targets))
                .collect();
        }
        // Each partition is asked once, for all of its own.
        let mut homes: BTreeMap<PartitionKey, (Arc<Partition>, Vec<Item>)> = BTreeMap::new();
        for target in targets {
            for open in self.around(partitions, target) {
                let home = homes.entry(open.key.clone());
                home.or_insert_with(|| (open, Vec::new()))
                    .1
                    .push(Arc::clone(target));
            }
        }
        homes
            .values()
            .flat_map(|(open, targets)| open.naming(link, targets))
            .collect()
    }

    /// The rows whose place is the partition that `owner` stands for: the
    /// rows of every type that is kept there, and the routed ones that are in
    /// it or on their way to it.
    pub(crate) fn living_in(&self, owner: &Item) -> Vec<Item> {
        let Some(partitions) = self.partitions.as_deref() else {
            return Vec::new();
        };
        let Some(key) = partitions.opened_by(owner.entity_type(), &owner.id()) else {
            return Vec::new();
        };
        let open = self.partition(partitions, &key);
        let mut rows = Vec::new();
        for kind in partitions.schema.routes.keys() {
            if let Some(placements) = partitions.placements.get(kind) {
                self.note_routed(partitions, kind);
                let placed = placements.rows.iter();
                rows.extend(
                    placed
                        .filter(|placed| placed.value().key() == Some(&key))
                        .filter_map(|placed| placed.value().row().cloned()),
                );
            } else if let Some(open) = &open {
                rows.extend(open.admitted_rows(kind));
            }
        }
        rows
    }

    /// Whether the place of `row`, by what it says, is the partition that
    /// `owner` stands for.
    pub(crate) fn is_in(&self, owner: &Item, row: &Item) -> bool {
        let Some(partitions) = self.partitions_of(row.entity_type()) else {
            return false;
        };
        let Some(key) = partitions.opened_by(owner.entity_type(), &owner.id()) else {
            return false;
        };
        if partitions.placements.contains_key(row.entity_type()) {
            self.note_routed(partitions, row.entity_type());
            return partitions.home_of(row.as_ref()) == Some(key);
        }
        partitions.key_of(row) == Some(key)
    }

    /// The partition of a row as it is, or as it would be written.
    fn place(&self, row: &Item, is_written: bool) -> Option<PartitionKey> {
        let partitions = self.partitions_of(row.entity_type())?;
        self.note_routed(partitions, row.entity_type());
        let placed = is_written.then(|| partitions.placement(row.entity_type(), &row.id()));
        placed
            .flatten()
            .or_else(|| partitions.home_of(row.as_ref()))
    }

    /// Whether a write of `after` takes the row `now` to another partition.
    pub(crate) fn moves(&self, now: &Item, after: &Item) -> bool {
        self.place(now, true) != self.place(after, false)
    }

    /// Whether `other` is where `row` looks for what is beside it. Each says
    /// whether the row is written, or how a write would leave it.
    pub(crate) fn is_beside(&self, row: (&Item, bool), other: (&Item, bool)) -> bool {
        self.partitions_of(other.0.entity_type()).is_none()
            || self.place(row.0, row.1) == self.place(other.0, other.1)
    }

    /// The row whose partition `row` is kept in by its own fields.
    pub(crate) fn room_of(&self, row: &Item) -> Option<EntityRef> {
        let partitions = self.partitions.as_deref()?;
        let key = partitions.key_of(row)?;
        Some(EntityRef::new(partitions.schema.lifecycle?, key.as_str()))
    }

    /// The edges that a deletion of `end` takes with it.
    ///
    /// # Errors
    /// Returns the refusal of an edge that keeps its end.
    pub(crate) fn edges_at(&self, end: &Item) -> Result<Vec<Item>, String> {
        let at = EntityRef::new(end.entity_type(), end.id());
        let mut taken = Vec::new();
        for (registration, edge) in self.incident(end)? {
            if is_taken(registration, &edge, &at)? {
                taken.push(edge);
            }
        }
        Ok(taken)
    }

    /// The edges that can not be where they are without `end`, and which of
    /// their ends it is.
    pub(crate) fn needing(&self, end: &Item) -> Result<Vec<(Item, EndPosition)>, String> {
        let at = EntityRef::new(end.entity_type(), end.id());
        // The graph of a partition alone knows its edge types.
        let position = |edge: &Item| {
            let partitions = self.partitions_of(edge.entity_type());
            let home = partitions.map(|partitions| {
                let key = self.place(edge, true)?;
                partitions.get(&key)
            });
            let needed = home.map_or_else(
                || Some(self.server.graph_index()?.needed_ends(edge.as_ref())),
                |home| Some(home?.ctx.graph_index()?.needed_ends(edge.as_ref())),
            );
            needed?.into_iter().find(|(_, end)| *end == at)
        };
        let edges = self.incident(end)?.into_iter();
        Ok(edges
            .filter_map(|(_, edge)| position(&edge).map(|(position, _)| (edge, position)))
            .collect())
    }

    /// The edges beside `end` that a deletion of it takes or that refuse it.
    fn incident(&self, end: &Item) -> Result<Vec<(&'static EdgeRegistration, Item)>, String> {
        let at = EntityRef::new(end.entity_type(), end.id());
        let is_at = |edge: &EdgeRegistration, row: &Item| -> Result<bool, String> {
            let ends = edge.ends_of(row.as_ref());
            let ends = ends.map_err(|error| error.to_string())?;
            Ok(ends
                .iter()
                .any(|(_, end, outlives)| !outlives && *end == at))
        };
        let in_graph = |server: &MykoServerContext| -> Result<Vec<_>, String> {
            let Some(graph) = server.graph_index() else {
                return Ok(Vec::new());
            };
            let edges = graph.edges_at(&at).map_err(|error| error.to_string())?;
            let registered = |edge: Item| Some((graph.registration(edge.entity_type())?, edge));
            Ok(edges.into_iter().filter_map(registered).collect())
        };
        let mut edges = in_graph(self.server)?;
        let Some(partitions) = self.partitions.as_deref() else {
            return Ok(edges);
        };
        let kinds: Vec<_> = inventory::iter::<EdgeRegistration>
            .into_iter()
            .filter(|edge| partitions.is_partitioned(edge.edge_type))
            .filter(|edge| edge.goes_with(end.entity_type()))
            .collect();
        let (routed, kept): (Vec<_>, Vec<_>) = kinds
            .into_iter()
            .partition(|edge| partitions.placements.contains_key(edge.edge_type));
        for edge in routed {
            self.note_routed(partitions, edge.edge_type);
            let placements = partitions.placements.get(edge.edge_type);
            for placed in placements
                .iter()
                .flat_map(|placements| placements.rows.iter())
            {
                if let Some(row) = placed.value().row()
                    && is_at(edge, row)?
                {
                    edges.push((edge, Arc::clone(row)));
                }
            }
        }
        if kept.is_empty() {
            return Ok(edges);
        }
        for open in self.around(partitions, end) {
            // The graph of a partition lacks the rows on their way there. They
            // are read before it, as in `admitted_rows`.
            let on_their_way: Vec<_> = kept
                .iter()
                .map(|edge| (*edge, open.transit.all_leave(edge.edge_type)))
                .collect();
            let mut found: BTreeMap<_, _> = in_graph(&open.ctx)?
                .into_iter()
                .map(|(edge, row)| ((edge.edge_type, row.id()), (edge, row)))
                .collect();
            for (edge, leave) in on_their_way {
                for (id, leaves) in leave {
                    let place = (edge.edge_type, id);
                    match leaves.into_row() {
                        Some(row) if is_at(edge, &row)? => drop(found.insert(place, (edge, row))),
                        _ => drop(found.remove(&place)),
                    }
                }
            }
            edges.extend(found.into_values());
        }
        Ok(edges)
    }
}

/// Whether `edge` goes with `end`, by what its type says of an end that is
/// deleted.
///
/// # Errors
/// Returns the refusal of an edge that keeps its end.
pub fn is_taken(
    registration: &EdgeRegistration,
    edge: &Item,
    end: &EntityRef,
) -> Result<bool, String> {
    let at = (registration.extract)(edge.as_ref()).map_err(|error| error.to_string())?;
    let mut is_taken = false;
    for (named, policy) in [
        (&at.a, registration.a_delete),
        (&at.b, registration.b_delete),
    ] {
        if named.entity != *end {
            continue;
        }
        match policy {
            EndpointDeletePolicy::RetainDangling => {}
            EndpointDeletePolicy::CascadeEdge => is_taken = true,
            EndpointDeletePolicy::RestrictEndpointDelete => {
                return Err(format!(
                    "cannot delete {}:{}; {} edge {} is incident",
                    end.entity_type,
                    end.id,
                    edge.entity_type(),
                    edge.id()
                ));
            }
        }
    }
    Ok(is_taken)
}

impl Partition {
    /// The rows of `entity_type` with every admitted write.
    fn admitted_rows(&self, entity_type: &str) -> Vec<Item> {
        // Read before the store: a write that is applied in between is then
        // counted from here, and not missed.
        let on_their_way = self.transit.all_leave(entity_type);
        let mut rows: BTreeMap<Arc<str>, Item> =
            self.store(entity_type).snapshot().into_iter().collect();
        for (id, leaves) in on_their_way {
            match leaves.into_row() {
                Some(row) => drop(rows.insert(id, row)),
                None => drop(rows.remove(&id)),
            }
        }
        rows.into_values().collect()
    }

    /// The row with every admitted write.
    pub(super) fn row(&self, entity_type: &str, id: &Arc<str>) -> Option<Item> {
        self.transit
            .leaves(entity_type, id)
            .map_or_else(|| self.store(entity_type).get_value(id), Leaves::into_row)
    }

    /// The rows here that name one of `targets` through `link`, with every
    /// admitted write.
    fn naming(&self, link: &Link, targets: &[Item]) -> Vec<Item> {
        // Read before the store, as in `admitted_rows`.
        let on_their_way = self.transit.all_leave(link.kind);
        let found = Stored(&self.ctx).naming(link, targets);
        if on_their_way.is_empty() {
            return found;
        }
        let named = named(targets);
        let mut rows: BTreeMap<Arc<str>, Item> =
            found.into_iter().map(|row| (row.id(), row)).collect();
        for (id, leaves) in on_their_way {
            let row = leaves.into_row();
            match row.filter(|row| link.names_any(row.as_ref(), &named)) {
                Some(row) => drop(rows.insert(id, row)),
                None => drop(rows.remove(&id)),
            }
        }
        rows.into_values().collect()
    }
}

impl Partitions {
    /// The types whose rows a partition drops when it closes, when a row of
    /// `entity_type` stands for it. A routed row waits outside and is back
    /// when its partition opens again.
    pub(crate) fn dropped_with(&self, entity_type: &str) -> Vec<&'static str> {
        if self.schema.lifecycle != Some(entity_type) {
            return Vec::new();
        }
        self.schema
            .routes
            .iter()
            .filter(|(_, route)| matches!(route, Route::Keyed(_)))
            .map(|(kind, _)| *kind)
            .collect()
    }

    /// The partition that a row of `entity_type` with this id stands for.
    fn opened_by(&self, entity_type: &str, id: &Arc<str>) -> Option<PartitionKey> {
        (self.schema.lifecycle == Some(entity_type)).then(|| PartitionKey::new(Arc::clone(id)))
    }

    pub(crate) fn key_of(&self, item: &Item) -> Option<PartitionKey> {
        match self.schema.routes.get(item.entity_type())? {
            Route::Keyed(key_of) => key_of(item.as_ref()),
            Route::Resolved { .. } => None,
        }
    }
}

impl MykoServerContext {
    /// Runs `act`, which looks at the rows of this partition and then writes
    /// `item` there, while nobody else writes in it. Everywhere else, and for a
    /// routed row, whose write can wait for another partition, it only runs it.
    /// So it does inside a write of this partition, which holds the gate.
    pub(crate) fn in_one_step<T>(&self, item: &Item, act: impl FnOnce() -> T) -> T {
        if self.partition_key().is_none() || self.keyed_to(item).is_none() {
            return act();
        }
        // In the order of every write.
        let reaches = reaches_access(std::iter::once(item));
        self.registry.access_gate().hold(false, reaches, || {
            self.registry.transactions.coordinate(true, act)
        })
    }

    /// Whether this is a partition, and a row of `kind` that is `it` was
    /// admitted and is not in its store yet.
    pub(crate) fn is_on_its_way(&self, kind: &str, it: impl Fn(&Item) -> bool) -> bool {
        let home = self
            .partition_key()
            .and_then(|key| self.partitions()?.get(key));
        home.is_some_and(|home| {
            home.transit
                .all_leave(kind)
                .into_iter()
                .filter_map(|(_, leaves)| leaves.into_row())
                .any(|row| it(&row))
        })
    }

    /// Runs `act` while nobody else writes shared data or what `reads` names,
    /// and no partition opens or closes. Returns `None` without running it
    /// when one was opening, closing or being routed to, once that is over.
    ///
    /// Everybody else waits meanwhile, so `act` reads no history and waits for
    /// no disk.
    pub(crate) fn hold<T>(&self, reads: &Reads, act: impl FnOnce() -> T) -> Option<T> {
        let Some(partitions) = self.partitions() else {
            return Some(self.registry.coordinate_exclusive(act));
        };
        let held = self.registry.coordinate_exclusive(|| {
            // One who holds it can be waiting for a gate held here.
            let _topology = partitions
                .topology
                .try_hold(parking_lot::ReentrantMutex::try_lock)?;
            let mut open: Vec<_> = if reads.every {
                partitions.all()
            } else {
                let keys = reads.keys.iter();
                keys.filter_map(|key| partitions.get(key)).collect()
            };
            open.sort_by(|a, b| a.key.cmp(&b.key));
            let gates = open.iter().map(|open| &open.ctx.registry.transactions);
            Some(TransactionCoordinator::hold_each(gates, || {
                let _stripes: Vec<_> = reads
                    .routed
                    .iter()
                    .filter_map(|kind| partitions.placements.get(kind))
                    .map(super::Placements::lock_all)
                    .collect();
                // With every partition held, nothing can arrive in one.
                let _arrivals =
                    (reads.nowhere_else && !reads.every).then(|| self.registry.keep_arrivals());
                act()
            }))
        });
        if held.is_none() {
            drop(partitions.topology.take(parking_lot::ReentrantMutex::lock));
        }
        held
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::{PartitionKey, Reads};
    use crate::server::partition::testing::rooms;

    /// A partition that opens or closes changes which rows there are to hold.
    /// Whoever does that can wait for a gate that the caller holds, so the
    /// caller lets go, waits and says that it did nothing.
    #[test]
    fn nothing_runs_while_a_partition_opens_or_closes() {
        let root = rooms();
        let partitions = root.partitions().expect("it has partitions");
        let (locks, is_locked) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _topology = partitions.topology.take(parking_lot::ReentrantMutex::lock);
                assert!(locks.send(()).is_ok());
                std::thread::sleep(std::time::Duration::from_millis(100));
            });
            assert!(is_locked.recv().is_ok());
            let ran = root.hold(&Reads::default(), || ());
            assert!(ran.is_none(), "it ran while a partition was changing");
            // It came back once that was over.
            assert!(
                partitions
                    .topology
                    .try_hold(parking_lot::ReentrantMutex::try_lock)
                    .is_some()
            );
        });
        assert!(root.hold(&Reads::default(), || ()).is_some());
    }

    #[test]
    fn what_is_held_covers_what_was_read_and_no_more() {
        let of = |key: &str| Reads {
            keys: [PartitionKey::new(key)].into(),
            ..Reads::default()
        };
        let every = Reads {
            every: true,
            ..Reads::default()
        };
        let nowhere_else = Reads {
            nowhere_else: true,
            ..Reads::default()
        };
        let routed = Reads {
            routed: ["Mark"].into(),
            ..Reads::default()
        };
        assert!(every.covers(&of("a")) && every.covers(&nowhere_else));
        for part in [&of("a"), &nowhere_else, &routed] {
            assert!(!part.covers(&every));
            assert!(!part.covers(&of("b")));
        }
        assert!(!every.covers(&routed) && !of("a").covers(&nowhere_else));
        let mut held = of("a");
        for more in [of("b"), nowhere_else, routed, every] {
            assert!(!held.covers(&more));
            held.add(&more);
            assert!(held.covers(&more) && held.covers(&of("a")));
        }
    }
}
