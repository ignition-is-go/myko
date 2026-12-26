//! Reversals: rows read, checked and written where they live, in root or in
//! a partition.
//!
//! A reversal spans root and partitions as an ordinary command does. Its
//! shared rows are written in root, and what it does in a partition is
//! admitted on the writer's thread and queued there behind the shared write.
//! It never waits for a partition's work. It holds the gates of the
//! partitions it touches only while it compares and admits its rows, which
//! it does in memory.
//!
//! Lock order: root's gates, the topology, the partitions' gates by key, the
//! stripes of routed rows, and then the third and later ones of
//! `StoreRegistry::in_order`.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use super::{Item, MykoServerContext, Partition, PartitionKey, Partitions, Route, Write};
use crate::{
    graph::{EdgeApplyMode, GraphIndex},
    request::RequestContext,
    server::{Origin, PersistError, ProposedState, WriteAuthority, authorize_rows},
    wire::MEventType,
};

/// Rows to set and rows to delete, no row twice.
#[derive(Clone, Default)]
pub struct Replacement {
    pub(crate) upserts: Vec<Item>,
    pub(crate) deletes: Vec<Item>,
}

impl Replacement {
    pub(crate) const fn is_empty(&self) -> bool {
        self.upserts.is_empty() && self.deletes.is_empty()
    }

    fn add(&mut self, item: Item, change: MEventType) {
        match change {
            MEventType::SET => self.upserts.push(item),
            MEventType::DEL => self.deletes.push(item),
        }
    }

    fn proposed<'a>(
        &'a self,
        ctx: &'a MykoServerContext,
        request: &Arc<RequestContext>,
    ) -> ProposedState<'a> {
        ProposedState {
            server: Some(ctx),
            request: Some(Arc::clone(request)),
            host_id: ctx.host_id,
            registry: &ctx.registry,
            upserts: &self.upserts,
            deletes: &self.deletes,
        }
    }

    fn and(&self, other: &Self) -> Self {
        let both = |a: &[Item], b: &[Item]| a.iter().chain(b).cloned().collect();
        Self {
            upserts: both(&self.upserts, &other.upserts),
            deletes: both(&self.deletes, &other.deletes),
        }
    }
}

/// What a reversal does in one partition.
struct Part {
    partition: Arc<Partition>,
    rows: Replacement,
    /// Rows that the reversal writes in another partition. They leave this
    /// one, and the log says nothing of it.
    leaving: Vec<Item>,
}

/// A reversal, split by where its rows live.
#[derive(Default)]
pub struct ReversalPlan {
    shared: Replacement,
    keyed: BTreeMap<PartitionKey, Part>,
    routed: BTreeMap<&'static str, Replacement>,
}

fn not_open(item: &Item, key: &PartitionKey) -> String {
    format!(
        "{}:{} cannot be read: partition {key} is not open",
        item.entity_type(),
        item.id()
    )
}

/// Runs `act` holding the gate of each of `partitions` exclusively.
fn hold_gates<T>(partitions: &[Arc<Partition>], act: impl FnOnce() -> T) -> T {
    match partitions.split_first() {
        None => act(),
        Some((first, rest)) => {
            // Boxed, or the closures would nest without end in the type.
            let act: Box<dyn FnOnce() -> T + '_> = Box::new(act);
            first
                .ctx
                .registry
                .transactions
                .coordinate(true, || hold_gates(rest, act))
        }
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

    /// Record what `part` does here, and return the job that applies it. The
    /// caller holds this partition's gate and has checked the rows.
    fn admit_part(part: Part) -> Result<super::Job, PersistError> {
        let Part {
            partition,
            rows,
            leaving,
        } = part;
        for (items, change) in [
            (&rows.deletes, MEventType::DEL),
            (&rows.upserts, MEventType::SET),
        ] {
            for item in items {
                let before = partition.admitted(item);
                partition
                    .ctx
                    .persist_mutation(item, change, before.as_ref())?;
            }
        }
        partition.send_off(&rows.deletes, MEventType::DEL);
        partition.send_off(&leaving, MEventType::DEL);
        for item in &leaving {
            partition.remember(item, MEventType::DEL);
        }
        partition.send_off(&rows.upserts, MEventType::SET);
        let provenance = partition.ctx.current_provenance();
        Ok(Box::new(move || {
            let _operation = partition.ctx.restore_operation(provenance);
            for item in &leaving {
                drop(partition.take(item.entity_type(), &item.id()));
            }
            let applied = partition.domain.enter(|| {
                partition
                    .ctx
                    .apply_admitted_replacement(rows.upserts.clone(), rows.deletes.clone())
            });
            if let Err(error) = applied {
                partition.fail(error);
            }
            for items in [&rows.deletes, &leaving, &rows.upserts] {
                partition.arrive(items);
            }
        }))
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

    /// The latest admitted value of the row that `last` was a value of.
    fn admitted_row(&self, last: &Item) -> Result<Option<Item>, String> {
        let (kind, id) = (last.entity_type(), last.id());
        if let Some(placements) = self.placements.get(kind) {
            return Ok(placements
                .rows
                .get(&id)
                .and_then(|placed| placed.value().row().cloned()));
        }
        let key = self
            .key_of(last)
            .ok_or_else(|| format!("{kind}:{id} cannot be read: it names no partition"))?;
        self.get(&key)
            .map(|partition| partition.admitted(last))
            .ok_or_else(|| not_open(last, &key))
    }

    /// The rows of a partitioned type in every open partition, and the routed
    /// ones that wait for a partition.
    fn admitted_rows(&self, entity_type: &str) -> Vec<Item> {
        if let Some(placements) = self.placements.get(entity_type) {
            return placements
                .rows
                .iter()
                .filter_map(|placed| placed.value().row().cloned())
                .collect();
        }
        self.all()
            .iter()
            .flat_map(|partition| partition.admitted_rows(entity_type))
            .collect()
    }

    /// Whether an open partition has the row, or it waits for one.
    fn has(&self, entity_type: &str, id: &Arc<str>) -> bool {
        if let Some(placements) = self.placements.get(entity_type) {
            return placements
                .rows
                .get(id)
                .is_some_and(|placed| placed.value().row().is_some());
        }
        self.all()
            .iter()
            .any(|partition| partition.has(entity_type, id))
    }

    fn split(&self, rows: Replacement) -> Result<ReversalPlan, String> {
        let mut plan = ReversalPlan::default();
        let changes = rows
            .deletes
            .into_iter()
            .map(|item| (item, MEventType::DEL))
            .chain(rows.upserts.into_iter().map(|item| (item, MEventType::SET)));
        for (item, change) in changes {
            match self.schema.routes.get(item.entity_type()) {
                None => plan.shared.add(item, change),
                Some(Route::Resolved { .. }) => plan
                    .routed
                    .entry(item.entity_type())
                    .or_default()
                    .add(item, change),
                Some(Route::Keyed(key_of)) => {
                    let key = key_of(item.as_ref()).ok_or_else(|| {
                        format!(
                            "{}:{} cannot be restored: it names no partition",
                            item.entity_type(),
                            item.id()
                        )
                    })?;
                    // A row whose key changed is in its former partition too.
                    for other in self.all() {
                        if other.key != key
                            && let Some(row) = other.admitted(&item)
                        {
                            Self::part(&mut plan, &other).leaving.push(row);
                        }
                    }
                    let partition = self.get(&key).ok_or_else(|| {
                        format!(
                            "{}:{} cannot be restored: partition {key} is not open",
                            item.entity_type(),
                            item.id()
                        )
                    })?;
                    Self::part(&mut plan, &partition).rows.add(item, change);
                }
            }
        }
        Ok(plan)
    }

    fn part<'a>(plan: &'a mut ReversalPlan, partition: &Arc<Partition>) -> &'a mut Part {
        plan.keyed
            .entry(partition.key.clone())
            .or_insert_with(|| Part {
                partition: Arc::clone(partition),
                rows: Replacement::default(),
                leaving: Vec::new(),
            })
    }

    /// The partition's rows of `plan`, with the routed ones, by partition.
    fn by_home(&self, plan: &ReversalPlan) -> Vec<(Arc<Partition>, Replacement)> {
        let mut homes: BTreeMap<PartitionKey, (Arc<Partition>, Replacement)> = plan
            .keyed
            .iter()
            .map(|(key, part)| {
                (
                    key.clone(),
                    (Arc::clone(&part.partition), part.rows.clone()),
                )
            })
            .collect();
        for (entity_type, rows) in &plan.routed {
            for (items, change) in [
                (&rows.upserts, MEventType::SET),
                (&rows.deletes, MEventType::DEL),
            ] {
                for item in items {
                    let Some(partition) = self
                        .placement(entity_type, &item.id())
                        .or_else(|| self.home_of(item.as_ref()))
                        .and_then(|key| self.get(&key))
                    else {
                        continue;
                    };
                    homes
                        .entry(partition.key.clone())
                        .or_insert_with(|| (partition, Replacement::default()))
                        .1
                        .add(Arc::clone(item), change);
                }
            }
        }
        homes.into_values().collect()
    }

    /// Queue what the reversal still has to do in partitions. One that the
    /// shared rows closed has nothing left to do it in.
    fn queue_reversal(&self) {
        let jobs = std::mem::take(&mut *self.reversing.lock());
        for (key, job) in jobs {
            if let Some(partition) = self.get(&key) {
                partition.follow(job);
            }
        }
    }
}

impl MykoServerContext {
    /// The latest admitted value of the row that `last` was a value of,
    /// where it lives now.
    ///
    /// # Errors
    /// Says why it cannot be read. The row is then not known to be absent.
    pub(crate) fn admitted_row(&self, last: &Item) -> Result<Option<Item>, String> {
        let (kind, id) = (last.entity_type(), last.id());
        if self.exists_unloaded(kind, &id) {
            return Err(format!(
                "{kind}:{id} cannot be read: this server did not load it"
            ));
        }
        match self.partitions() {
            Some(partitions) if partitions.is_partitioned(kind) => partitions.admitted_row(last),
            _ => Ok(self
                .registry
                .get(kind)
                .and_then(|store| store.get_value(&id))),
        }
    }

    /// Every admitted row of `kind`, wherever it lives.
    pub(crate) fn admitted_rows(&self, kind: &str) -> Vec<Item> {
        match self.partitions() {
            Some(partitions) if partitions.is_partitioned(kind) => partitions.admitted_rows(kind),
            _ => self.registry.get(kind).map_or_else(Vec::new, |store| {
                store.snapshot().into_iter().map(|(_, row)| row).collect()
            }),
        }
    }

    /// The admitted rows that close with the row `id` of `entity_type`, when
    /// that stands for an open partition.
    pub(crate) fn rows_closed_with(&self, entity_type: &str, id: &Arc<str>) -> Vec<Item> {
        let Some(partitions) = self.partitions() else {
            return Vec::new();
        };
        let Some(partition) = partitions
            .opened_by(entity_type, id)
            .and_then(|key| partitions.get(&key))
        else {
            return Vec::new();
        };
        partitions
            .closes_with(entity_type)
            .into_iter()
            .flat_map(|kind| partition.admitted_rows(kind))
            .collect()
    }

    /// Whether the row exists, wherever it lives and whether or not this
    /// server loaded it.
    pub(crate) fn has_row(&self, kind: &str, id: &Arc<str>) -> bool {
        if self.exists_unloaded(kind, id) {
            return true;
        }
        match self.partitions() {
            Some(partitions) if partitions.is_partitioned(kind) => partitions.has(kind, id),
            _ => self
                .registry
                .get(kind)
                .is_some_and(|store| store.get_value(id).is_some()),
        }
    }

    /// Root's graph projection and each open partition's.
    pub(crate) fn graphs(&self) -> Vec<Arc<GraphIndex>> {
        let partitions = self
            .partitions()
            .map_or_else(Vec::new, |partitions| partitions.all());
        self.graph_index()
            .into_iter()
            .chain(
                partitions
                    .iter()
                    .filter_map(|partition| partition.ctx.graph_index()),
            )
            .cloned()
            .collect()
    }

    /// Runs `act` while nobody else writes shared data or a row in a
    /// partition that `rows` live in or stand for. Returns `None` without
    /// running it when a partition was opening, closing or being routed to,
    /// once that is over.
    pub(crate) fn hold_for_reversal<T>(&self, rows: &[Item], act: impl FnOnce() -> T) -> Option<T> {
        let Some(partitions) = self.partitions() else {
            return Some(self.registry.coordinate_exclusive(act));
        };
        let keys: BTreeSet<_> = rows
            .iter()
            .filter_map(|item| {
                partitions
                    .key_of(item)
                    .or_else(|| partitions.opened_by(item.entity_type(), &item.id()))
            })
            .collect();
        let routed: BTreeSet<_> = rows.iter().map(|item| item.entity_type()).collect();
        let held = self.registry.coordinate_exclusive(|| {
            // One who holds it can be waiting for a gate held here.
            let _topology = partitions.topology.try_lock()?;
            let open: Vec<_> = keys.iter().filter_map(|key| partitions.get(key)).collect();
            Some(hold_gates(&open, || {
                let _stripes: Vec<_> = routed
                    .iter()
                    .filter_map(|kind| partitions.placements.get(kind))
                    .flat_map(|placements| placements.stripes.iter())
                    .map(parking_lot::ReentrantMutex::lock)
                    .collect();
                act()
            }))
        });
        if held.is_none() {
            drop(partitions.topology.lock());
        }
        held
    }

    /// Split a reversal by where its rows live.
    ///
    /// # Errors
    /// Says which row cannot be written, because its partition is not open.
    pub(crate) fn plan_reversal(&self, rows: Replacement) -> Result<ReversalPlan, String> {
        match self.partitions() {
            Some(partitions) => partitions.split(rows),
            None => Ok(ReversalPlan {
                shared: rows,
                ..ReversalPlan::default()
            }),
        }
    }

    /// Run everything that can refuse the reversal, over what it leaves in
    /// root and in each partition.
    ///
    /// # Errors
    /// Returns the refusal. Nothing is written.
    pub(crate) fn check_reversal(
        &self,
        plan: &ReversalPlan,
        request: &Arc<RequestContext>,
        writer: Option<&WriteAuthority>,
    ) -> Result<(), String> {
        let check = |ctx: &Self, own: &Replacement, all: &Replacement| -> Result<(), String> {
            if writer.is_some() {
                let before = |row: &Item| self.admitted_row(row).ok().flatten();
                authorize_rows(writer, Some(&before), &own.proposed(ctx, request))
                    .map_err(|denied| denied.to_string())?;
                ctx.preflight_replacement(&own.upserts, &own.deletes)?;
            }
            all.proposed(ctx, request).validate(true)
        };
        if !plan.shared.is_empty() {
            check(self, &plan.shared, &plan.shared)?;
        }
        let homes = self
            .partitions()
            .map_or_else(Vec::new, |partitions| partitions.by_home(plan));
        for (partition, rows) in homes {
            if let Some(failed) = partition.failed("undo") {
                return Err(failed.message);
            }
            check(&partition.ctx, &rows, &plan.shared.and(&rows))?;
        }
        Ok(())
    }

    /// Write a reversal that [`check_reversal`](Self::check_reversal) let
    /// pass, still holding what it held. `write_shared` writes the shared
    /// rows.
    ///
    /// # Errors
    /// Returns the error of the first write that failed.
    pub(crate) fn write_reversal<E>(
        &self,
        plan: ReversalPlan,
        write_shared: impl FnOnce(Replacement) -> Result<(), E>,
        failed: impl Fn(PersistError) -> E,
    ) -> Result<(), E> {
        let ReversalPlan {
            shared,
            keyed,
            routed,
        } = plan;
        let write_shared = |shared: Replacement| {
            if shared.is_empty() {
                Ok(())
            } else {
                write_shared(shared)
            }
        };
        let Some(partitions) = self.partitions() else {
            return write_shared(shared);
        };
        let mut admitted = Ok(());
        for (key, part) in keyed {
            match Partition::admit_part(part) {
                Ok(job) => drop(partitions.reversing.lock().insert(key, job)),
                Err(error) => {
                    admitted = Err(failed(error));
                    break;
                }
            }
        }
        let written = admitted.and_then(|()| write_shared(shared));
        // What was admitted is in the log, so it is applied after a failure
        // as well.
        partitions.queue_reversal();
        written?;
        for (entity_type, rows) in routed {
            for (items, change) in [
                (rows.deletes, MEventType::DEL),
                (rows.upserts, MEventType::SET),
            ] {
                let write = Write {
                    change,
                    origin: Origin::Local,
                    mode: EdgeApplyMode::Authoritative,
                    provenance: self.current_provenance(),
                    place: false,
                };
                partitions
                    .submit_resolved(entity_type, items, &write, true)
                    .map_err(&failed)?;
            }
        }
        Ok(())
    }
}
