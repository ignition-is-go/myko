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
//! Lock order: root's gates, the topology, the partitions' gates by key, the
//! stripes of routed rows, the arrivals, and then the third and later ones of
//! `StoreRegistry::in_order`. Nobody who holds a partition waits for a lock of
//! root that comes before it.

use std::{
    cell::{Ref, RefCell},
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
};

use super::{Item, MykoServerContext, Partition, PartitionKey, Partitions, Route};
use crate::{
    graph::{EdgeRegistration, EndpointDeletePolicy, EntityRef},
    server::reaches_access,
    store::transactions::TransactionCoordinator,
    wire::MEventType,
};

/// What was read in partitions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    /// All rows of a type, or that a row is in no partition.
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
    /// it lives now.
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
        self.partition(partitions, &key)
            .map(|partition| partition.admitted(last))
            .ok_or_else(|| format!("{kind}:{id} cannot be read: partition {key} is not open"))
    }

    /// Every admitted row of `kind`. Of a partitioned type these are the rows
    /// in every open partition, and the routed ones that wait for one.
    pub(crate) fn all(&self, kind: &str) -> Vec<Item> {
        let Some(partitions) = self.partitions_of(kind) else {
            return self
                .server
                .registry
                .get(kind)
                .map_or_else(Vec::new, |store| {
                    store.snapshot().into_iter().map(|(_, row)| row).collect()
                });
        };
        if let Some(placements) = partitions.placements.get(kind) {
            self.note_routed(partitions, kind);
            return placements
                .rows
                .iter()
                .filter_map(|placed| placed.value().row().cloned())
                .collect();
        }
        self.reads.borrow_mut().every = true;
        partitions
            .all()
            .iter()
            .flat_map(|partition| partition.admitted_rows(kind))
            .collect()
    }

    /// Whether the row exists, wherever it lives and whether or not this
    /// server loaded it.
    pub(crate) fn has(&self, kind: &str, id: &Arc<str>) -> bool {
        if self.server.exists_unloaded(kind, id) {
            return true;
        }
        let Some(partitions) = self.partitions_of(kind) else {
            return self
                .server
                .registry
                .get(kind)
                .is_some_and(|store| store.get_value(id).is_some());
        };
        if let Some(placements) = partitions.placements.get(kind) {
            self.note_routed(partitions, kind);
            return placements
                .rows
                .get(id)
                .is_some_and(|placed| placed.value().row().is_some());
        }
        // One that was read already is as good as any other that has it.
        let has = |partition: &Partition| partition.has(kind, id);
        let is_known = self
            .reads
            .borrow()
            .keys
            .iter()
            .filter_map(|key| partitions.get(key))
            .any(|partition| has(&partition));
        if is_known {
            return true;
        }
        let found = partitions.all().into_iter().find(|other| has(other));
        let mut reads = self.reads.borrow_mut();
        match &found {
            Some(partition) => {
                reads.keys.insert(partition.key.clone());
            }
            None => reads.every = true,
        }
        found.is_some()
    }

    /// The admitted rows that close with the row `id` of `kind`, when that
    /// stands for an open partition.
    pub(crate) fn closed_with(&self, kind: &str, id: &Arc<str>) -> Vec<Item> {
        let Some(partitions) = self.partitions.as_deref() else {
            return Vec::new();
        };
        let Some(partition) = partitions
            .opened_by(kind, id)
            .and_then(|key| self.partition(partitions, &key))
        else {
            return Vec::new();
        };
        partitions
            .closes_with(kind)
            .into_iter()
            .flat_map(|kind| partition.admitted_rows(kind))
            .collect()
    }

    /// The edges that a deletion of `parents` takes with it.
    ///
    /// # Errors
    /// Returns the refusal of an edge that keeps its end.
    pub(crate) fn edges_at(&self, parents: &[Item]) -> Result<Vec<Item>, String> {
        let mut edges = Vec::new();
        let ends: HashSet<_> = parents
            .iter()
            .map(|parent| EntityRef::new(parent.entity_type(), parent.id()))
            .collect();
        if let Some(graph) = self.server.graph_index() {
            for end in &ends {
                let plan = graph
                    .endpoint_delete_plan(end)
                    .map_err(|error| error.to_string())?;
                edges.extend(plan.cascade_edges);
            }
        }
        if self.partitions.is_none() {
            return Ok(edges);
        }
        // The graph of a partition lacks the rows on their way there.
        let kinds: BTreeSet<_> = parents.iter().map(|parent| parent.entity_type()).collect();
        for registration in inventory::iter::<EdgeRegistration> {
            if self.partitions_of(registration.edge_type).is_none()
                || !kinds.iter().any(|kind| registration.goes_with(kind))
            {
                continue;
            }
            for row in self.all(registration.edge_type) {
                let at = (registration.extract)(row.as_ref()).map_err(|error| error.to_string())?;
                let is_taken = [
                    (&at.a, registration.a_delete),
                    (&at.b, registration.b_delete),
                ]
                .into_iter()
                .any(|(end, policy)| {
                    policy != EndpointDeletePolicy::RetainDangling && ends.contains(&end.entity)
                });
                if is_taken {
                    edges.push(row);
                }
            }
        }
        Ok(edges)
    }
}

impl Partition {
    /// The rows of `entity_type` with every admitted write.
    fn admitted_rows(&self, entity_type: &str) -> Vec<Item> {
        // Read before the store: a write that is applied in between is then
        // counted from here, and not missed.
        let in_transit: Vec<_> = self
            .in_transit
            .lock()
            .iter()
            .filter(|((kind, _), _)| *kind == entity_type)
            .map(|((_, id), latest)| (Arc::clone(id), latest.clone()))
            .collect();
        let mut rows: BTreeMap<Arc<str>, Item> =
            self.store(entity_type).snapshot().into_iter().collect();
        for (id, (item, change)) in in_transit {
            match change {
                MEventType::SET => drop(rows.insert(id, item)),
                MEventType::DEL => drop(rows.remove(&id)),
            }
        }
        rows.into_values().collect()
    }

    fn has(&self, entity_type: &str, id: &Arc<str>) -> bool {
        let in_transit = self
            .in_transit
            .lock()
            .get(&(entity_type, Arc::clone(id)))
            .map(|(_, change)| *change == MEventType::SET);
        in_transit.unwrap_or_else(|| self.store(entity_type).get_value(id).is_some())
    }
}

impl Partitions {
    /// See [`MykoServerContext::closes_with`].
    pub(crate) fn closes_with(&self, entity_type: &str) -> Vec<&'static str> {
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
            home.in_transit
                .lock()
                .iter()
                .any(|((held, _), (row, change))| {
                    *held == kind && *change == MEventType::SET && it(row)
                })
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
            let _topology = partitions.topology.try_lock()?;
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
                    .flat_map(|placements| placements.stripes.iter())
                    .map(parking_lot::ReentrantMutex::lock)
                    .collect();
                // With every partition held, nothing can arrive in one.
                let _arrivals =
                    (reads.nowhere_else && !reads.every).then(|| self.registry.keep_arrivals());
                act()
            }))
        });
        if held.is_none() {
            drop(partitions.topology.lock());
        }
        held
    }
}

#[cfg(test)]
mod tests {
    use super::{PartitionKey, Reads};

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
