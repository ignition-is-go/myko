//! Rows read back from a persisted event log.
//!
//! A backend reads an ordered stream of events and hands each one to the
//! context it serves. The context decides where each row lands: a shared row
//! in root's store, a partitioned row in the partition that holds it, or held
//! until one does. A server without partitions is the case with none.

use std::{collections::BTreeMap, sync::Arc};

use super::{LogId, MykoServerContext, own_rows::Loaded};
use crate::{
    core::item::AnyItem,
    wire::{MEvent, MEventType},
};

type Row = (Arc<str>, Arc<dyn AnyItem>);

/// Rows a snapshot load gathers per type before writing them to a store.
const STORE_BATCH: usize = 512;

/// What a snapshot load did with the rows it was given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadSummary {
    /// Rows placed in a store.
    pub loaded: usize,
    /// Rows this host wrote itself and already holds a copy of, which are
    /// left as it holds them.
    pub own: usize,
    /// Rows that do not parse into the current shape of their type, or name
    /// a type this server does not know, by type. They stay in the log.
    pub unreadable: BTreeMap<Arc<str>, usize>,
    /// Rows no open partition takes yet, by type. They are kept, outside
    /// every partition, and land when one opens that takes them.
    pub held: BTreeMap<Arc<str>, usize>,
}

impl std::fmt::Display for LoadSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "loaded {} rows", self.loaded)?;
        let list = |map: &BTreeMap<Arc<str>, usize>| {
            map.iter()
                .map(|(entity_type, count)| format!("{entity_type}={count}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if !self.held.is_empty() {
            write!(f, "; held, waiting for a partition: {}", list(&self.held))?;
        }
        if !self.unreadable.is_empty() {
            write!(
                f,
                "; unreadable, left in the log: {}",
                list(&self.unreadable)
            )?;
        }
        Ok(())
    }
}

/// A snapshot being loaded into a context. Push every row, then
/// [`finish`](Self::finish).
pub struct LogLoad {
    ctx: MykoServerContext,
    host_id: String,
    batches: std::collections::HashMap<Arc<str>, Vec<Row>>,
    /// Rows a partition schema has a say in, applied after the shared rows.
    placed: Vec<Arc<dyn AnyItem>>,
    written: Vec<(Arc<str>, Arc<str>)>,
    sent: Vec<Arc<str>>,
    summary: LoadSummary,
}

impl LogLoad {
    pub(crate) fn new(
        ctx: &MykoServerContext,
        written: Vec<(Arc<str>, Arc<str>)>,
        sent: Vec<Arc<str>>,
    ) -> Self {
        Self {
            ctx: ctx.clone(),
            host_id: ctx.host_id.to_string(),
            batches: std::collections::HashMap::new(),
            placed: Vec::new(),
            written,
            sent,
            summary: LoadSummary::default(),
        }
    }

    /// The type and id of each item this host has a write of that its reader
    /// had not read back when the load began. Push the latest row of each
    /// of them even when it is a delete: the host may hold the item from a
    /// write the log orders before that delete.
    #[must_use]
    pub fn written(&self) -> &[(Arc<str>, Arc<str>)] {
        &self.written
    }

    /// The transaction ids of the rows this host sent for the items of
    /// [`written`](Self::written). Hand each row of them that is at or below
    /// the snapshot to [`in_snapshot`](Self::in_snapshot), so that the host
    /// can tell a write the snapshot already holds from one whose row its
    /// reader will read later. The host leaves an item as it is while it
    /// waits for such a row.
    #[must_use]
    pub fn sent(&self) -> &[Arc<str>] {
        &self.sent
    }

    /// A row of this host at or below the snapshot, with a transaction id
    /// of [`sent`](Self::sent): its reader will not read it. The row need not
    /// be the latest of its item.
    pub fn in_snapshot(&mut self, event: &MEvent) {
        if self.wrote(event) {
            self.ctx.own_rows.in_snapshot(event);
        }
    }

    /// [`push`](Self::push) a row of a log that numbers its rows. A row is
    /// left out while a write of this host for its item is ahead of the log,
    /// and compared with the store once none is.
    pub fn push_at(&mut self, id: LogId, event: &MEvent) {
        let writer = self.ctx.writer_of(event);
        let holds = self.holds_row(event);
        match self.ctx.own_rows.loaded(event, id, writer, holds) {
            Loaded::Store => self.push(event),
            Loaded::Leave => {
                if self.wrote(event) && event.change_type == MEventType::SET {
                    self.summary.own = self.summary.own.saturating_add(1);
                }
            }
        }
    }

    /// Whether a store of this context holds the item `event` names.
    fn holds_row(&self, event: &MEvent) -> bool {
        event
            .item
            .get("id")
            .and_then(|id| id.as_str())
            .zip(self.ctx.registry.get(&event.item_type))
            .is_some_and(|(id, store)| store.get_value(&Arc::from(id)).is_some())
    }

    fn wrote(&self, event: &MEvent) -> bool {
        event.source_id.as_deref() == Some(self.host_id.as_str())
    }

    /// Take one row of the snapshot: the latest event of one item. A SET
    /// loads the item. A delete by another host removes an item this host
    /// already holds, and nothing else: the log holds what it cascaded to.
    pub fn push(&mut self, event: &MEvent) {
        if event.change_type != MEventType::SET {
            // This host's copy is from a write later than its own delete.
            if !self.wrote(event) && self.holds_row(event) {
                self.ctx.remove_loaded(event);
            }
            return;
        }
        let Some(item) = self.ctx.parse_logged(event) else {
            let count = self
                .summary
                .unreadable
                .entry(Arc::clone(&event.item_type))
                .or_default();
            *count = count.saturating_add(1);
            return;
        };
        // NOTE(ts): A host id can outlive the process that used it: a host
        // restarted with a fixed id finds its earlier run's rows under its own
        // id and holds none of them. Only a row this process already holds is
        // its own write, so its copy stays. After `push_at` the reader
        // compares the two.
        if self.wrote(event) && self.holds(item.as_ref()) {
            self.summary.own = self.summary.own.saturating_add(1);
            return;
        }
        if self.ctx.places(item.entity_type()) {
            self.placed.push(item);
            return;
        }
        let entity_type: Arc<str> = Arc::from(item.entity_type());
        let entries = self.batches.entry(Arc::clone(&entity_type)).or_default();
        entries.push((item.id(), item));
        if entries.len() >= STORE_BATCH {
            let full = std::mem::take(entries);
            self.store(&entity_type, full);
        }
    }

    /// Whether this server already holds a row with `item`'s type and id:
    /// in root's store for a shared type, in the open partition that holds
    /// it for a partitioned one.
    fn holds(&self, item: &dyn AnyItem) -> bool {
        let entity_type = item.entity_type();
        let id = item.id();
        let holder = match self.ctx.partitions() {
            Some(partitions) if partitions.is_partitioned(entity_type) => {
                let Some(partition) = partitions
                    .placement(entity_type, &id)
                    .or_else(|| partitions.home_of(item))
                    .and_then(|key| partitions.get(&key))
                else {
                    return false;
                };
                partition.ctx().clone()
            }
            Some(partitions) => partitions.root().clone(),
            None => self.ctx.clone(),
        };
        holder
            .registry
            .get(entity_type)
            .is_some_and(|store| store.get_value(&id).is_some())
    }

    fn store(&mut self, entity_type: &Arc<str>, entries: Vec<Row>) {
        self.summary.loaded = self.summary.loaded.saturating_add(entries.len());
        self.ctx
            .registry
            .get_or_create(entity_type)
            .insert_many(entries);
    }

    /// Land what is still gathered: the rest of the shared rows, then every
    /// row a partition schema places.
    ///
    /// # Errors
    ///
    /// Returns an error when a placed row is refused.
    pub fn finish(mut self) -> Result<LoadSummary, super::persister::PersistError> {
        for (entity_type, entries) in std::mem::take(&mut self.batches) {
            self.store(&entity_type, entries);
        }
        self.ctx.own_rows.loaded_all();
        // NOTE(ts): Shared rows land in their stores without a write, so the
        // root graph projection, built with the context, has not seen them.
        // Placed rows project themselves as they land.
        if let Some(graph) = self.ctx.graph_index() {
            let _authority = graph.lock_authority();
            if let Err(error) = graph.rebuild() {
                return Err(super::persister::PersistError {
                    entity_type: Arc::from("graph"),
                    message: format!("graph projection rebuild failed: {error}"),
                });
            }
        }
        let placed = std::mem::take(&mut self.placed);
        if !placed.is_empty() {
            self.summary.loaded = self.summary.loaded.saturating_add(placed.len());
            self.ctx.place_logged(placed)?;
            let held = self.ctx.held_rows();
            self.summary.loaded = self
                .summary
                .loaded
                .saturating_sub(held.values().sum::<usize>());
            self.summary.held = held;
        }
        Ok(self.summary)
    }
}
