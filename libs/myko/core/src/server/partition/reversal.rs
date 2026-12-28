//! Reversals: rows checked and written where they live, in root or in a
//! partition.
//!
//! A reversal spans root and partitions as an ordinary command does. Its
//! shared rows are written in root, and what it does in a partition is
//! admitted on the writer's thread and queued there behind the shared write.
//! It never waits for a partition's work. What it holds while it checks and
//! writes, and in which order, is in `held.rs`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use super::{
    Item, LiveRows, Mutex, MykoServerContext, Partition, PartitionKey, Partitions, Route, Write,
};
use crate::{
    graph::EdgeApplyMode,
    request::RequestContext,
    server::{
        HistoryEntityKey, Origin, PersistError, ProposedState, WriteAuthority, authorize_rows,
    },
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

    /// The deletions, then the rows to set.
    fn changes(&self) -> impl Iterator<Item = (&Item, MEventType)> {
        let deletes = self.deletes.iter().map(|item| (item, MEventType::DEL));
        deletes.chain(self.upserts.iter().map(|item| (item, MEventType::SET)))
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
    /// The rows in partitions, with the routed ones, by partition.
    homes: Vec<(Arc<Partition>, Replacement)>,
}

impl ReversalPlan {
    /// The rows that it writes.
    pub(crate) fn rows(&self) -> Vec<HistoryEntityKey> {
        std::iter::once(&self.shared)
            .chain(self.keyed.values().map(|part| &part.rows))
            .chain(self.routed.values())
            .flat_map(Replacement::changes)
            .map(|(item, _)| HistoryEntityKey::new(item.entity_type(), item.id()))
            .collect()
    }
}

impl Part {
    /// The job that applies it, once its rows are in the log. They are on
    /// their way from here on. The rows are held.
    fn into_job(self) -> super::Job {
        let Self {
            partition,
            rows,
            leaving,
        } = self;
        for item in &leaving {
            partition.transit.sent(item, MEventType::DEL);
            partition.remember(item, MEventType::DEL);
        }
        for (item, change) in rows.changes() {
            partition.transit.sent(item, change);
            partition.remember(item, change);
        }
        let provenance = partition.ctx.current_provenance();
        Box::new(move || {
            let _operation = partition.ctx.restore_operation(provenance);
            for item in &leaving {
                partition.take_sent(item);
            }
            let applied = partition.domain.enter(|| {
                let rows = Replacement {
                    upserts: partition.standing(rows.upserts),
                    deletes: rows.deletes,
                };
                partition
                    .ctx
                    .apply_admitted_replacement(rows.upserts, rows.deletes)
            });
            if let Err(error) = applied {
                partition.fail(error);
            }
        })
    }
}

impl Partitions {
    fn split(&self, live: &LiveRows<'_>, rows: Replacement) -> Result<ReversalPlan, String> {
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
                    for (other, row) in live.elsewhere(self, &key, &item) {
                        Self::part(&mut plan, &other).leaving.push(row);
                    }
                    let partition = live.partition(self, &key).ok_or_else(|| {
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
        plan.homes = self.by_home(live, &plan);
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
    fn by_home(
        &self,
        live: &LiveRows<'_>,
        plan: &ReversalPlan,
    ) -> Vec<(Arc<Partition>, Replacement)> {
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
        for (item, change) in plan.routed.values().flat_map(Replacement::changes) {
            let Some(partition) = live.home(self, item) else {
                continue;
            };
            homes
                .entry(partition.key.clone())
                .or_insert_with(|| (partition, Replacement::default()))
                .1
                .add(Arc::clone(item), change);
        }
        homes.into_values().collect()
    }

    /// Give what a reversal does in partitions its place in the log, all of it
    /// as one where the store can. What has a place waits in `reversing` until
    /// it is queued, also after a failure.
    fn admit_parts(&self, keyed: BTreeMap<PartitionKey, Part>) -> Result<(), PersistError> {
        let rows: Vec<(Item, MEventType)> = keyed
            .values()
            .flat_map(|part| part.rows.changes())
            .map(|(item, change)| (Arc::clone(item), change))
            .collect();
        let rows: Vec<_> = rows.iter().map(|(item, change)| (item, *change)).collect();
        let leaving: Vec<_> = keyed
            .values()
            .flat_map(|part| part.leaving.clone())
            .collect();
        // No row is in two parts, so this says where each is written.
        let homes: HashMap<_, _> = keyed
            .values()
            .flat_map(|part| part.rows.changes().map(move |(item, _)| (part, item)))
            .map(|(part, item)| ((item.entity_type(), item.id()), Arc::clone(&part.partition)))
            .collect();
        let before = |item: &Item| {
            let home = homes.get(&(item.entity_type(), item.id()))?;
            home.admitted(item)
        };
        let leaving: Vec<_> = leaving.iter().collect();
        self.root.hand_over(&rows, &leaving, before, |taken| {
            let taken: HashSet<_> = taken
                .into_iter()
                .map(|item| (item.entity_type(), item.id()))
                .collect();
            let mut jobs = self.reversing.take(Mutex::lock);
            for (key, mut part) in keyed {
                for items in [
                    &mut part.rows.upserts,
                    &mut part.rows.deletes,
                    // One that has no place where it goes stays where it is.
                    &mut part.leaving,
                ] {
                    items.retain(|item| taken.contains(&(item.entity_type(), item.id())));
                }
                if !part.rows.is_empty() || !part.leaving.is_empty() {
                    jobs.insert(key, part.into_job());
                }
            }
        })
    }

    /// Queue what the reversal still has to do in partitions. One that the
    /// shared rows closed has nothing left to do it in.
    fn queue_reversal(&self) {
        let jobs = std::mem::take(&mut *self.reversing.take(Mutex::lock));
        for (key, job) in jobs {
            if let Some(partition) = self.get(&key) {
                partition.follow(job);
            }
        }
    }
}

impl MykoServerContext {
    /// Split a reversal by where its rows live.
    ///
    /// # Errors
    /// Says which row cannot be written, because its partition is not open.
    pub(crate) fn plan_reversal(
        &self,
        live: &LiveRows<'_>,
        rows: Replacement,
    ) -> Result<ReversalPlan, String> {
        match self.partitions() {
            Some(partitions) => partitions.split(live, rows),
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
        live: &LiveRows<'_>,
        plan: &ReversalPlan,
        request: &Arc<RequestContext>,
        writer: Option<&WriteAuthority>,
    ) -> Result<(), String> {
        let check = |ctx: &Self, own: &Replacement, all: &Replacement| -> Result<(), String> {
            if writer.is_some() {
                let before = |row: &Item| live.row(row).ok().flatten();
                authorize_rows(writer, Some(&before), &own.proposed(ctx, request))
                    .map_err(|denied| denied.to_string())?;
                ctx.preflight_replacement(&own.upserts, &own.deletes)?;
            }
            all.proposed(ctx, request).validate(true)
        };
        if !plan.shared.is_empty() {
            check(self, &plan.shared, &plan.shared)?;
        }
        for (partition, rows) in &plan.homes {
            if let Some(failed) = partition.failed("undo") {
                return Err(failed.message);
            }
            check(&partition.ctx, rows, &plan.shared.and(rows))?;
        }
        Ok(())
    }

    /// Write a reversal that [`check_reversal`](Self::check_reversal) let
    /// pass, still holding what it read. `write_shared` writes the shared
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
            ..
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
        let written = partitions
            .admit_parts(keyed)
            .map_err(&failed)
            .and_then(|()| write_shared(shared));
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
