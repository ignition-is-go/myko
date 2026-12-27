//! Rows read back from a persisted event log.
//!
//! A backend reads an ordered stream of events and hands each one to the
//! context it serves. The context decides where each row lands: a shared row
//! in root's store, a partitioned row in the partition that holds it, or held
//! until one does. A server without partitions is the case with none.

use std::{collections::BTreeMap, sync::Arc};

use super::MykoServerContext;
use crate::{
    core::item::{AnyItem, TypeKind, type_kind},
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
    /// Rows of transient types, by type. An earlier build stored them, and
    /// they stay in the log.
    pub transient: BTreeMap<Arc<str>, usize>,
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
        if !self.transient.is_empty() {
            write!(
                f,
                "; of transient types, left in the log: {}",
                list(&self.transient)
            )?;
        }
        Ok(())
    }
}

/// Why one row of a snapshot was not loaded. It stays in the log.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum NotLoaded {
    /// This server registers no such entity type.
    Unregistered,
    /// The row does not parse into the current shape of its type, for the
    /// reason given.
    Undecodable(String),
    /// The store holds the row's package at a level this build does not read.
    Held,
    /// Another node wrote the row, and its type lives in partitions here,
    /// where such rows are not shown.
    Partitioned,
    /// The type is transient. An earlier build stored the row.
    Transient,
}

/// A snapshot being loaded into a context. Push every row, then
/// [`finish`](Self::finish).
pub struct LogLoad {
    ctx: MykoServerContext,
    host_id: String,
    batches: std::collections::HashMap<Arc<str>, Vec<Row>>,
    /// Rows a partition schema has a say in, applied after the shared rows.
    placed: Vec<Arc<dyn AnyItem>>,
    summary: LoadSummary,
}

impl LogLoad {
    pub(crate) fn new(ctx: &MykoServerContext) -> Self {
        Self {
            ctx: ctx.clone(),
            host_id: ctx.host_id.to_string(),
            batches: std::collections::HashMap::new(),
            placed: Vec::new(),
            summary: LoadSummary::default(),
        }
    }

    /// Take one row of the snapshot: the latest event of one item. Only a
    /// SET loads anything. A row that cannot be loaded is counted in the
    /// summary.
    pub fn push(&mut self, event: &MEvent) {
        drop(self.try_push(event));
    }

    /// As [`push`](Self::push), and says why a row was not loaded.
    ///
    /// # Errors
    ///
    /// Returns why the row was not loaded. The load goes on without it.
    pub fn try_push(&mut self, event: &MEvent) -> Result<(), NotLoaded> {
        if event.change_type != MEventType::SET {
            return Ok(());
        }
        // NOTE(ts): not recorded as a row that exists. For the server it does
        // not: its source makes it again, and an ensured one is created again.
        if type_kind(&event.item_type) == TypeKind::Transient {
            let count = self
                .summary
                .transient
                .entry(Arc::clone(&event.item_type))
                .or_default();
            *count = count.saturating_add(1);
            return Err(NotLoaded::Transient);
        }
        let item = self.ctx.try_parse_logged(event).inspect_err(|why| {
            // A row that names no id is recorded all the same: a parent like
            // that still owns children.
            let id = event.item.get("id").and_then(|id| id.as_str());
            self.ctx
                .registry
                .unloaded()
                .leave(&event.item_type, id.unwrap_or_default(), why);
            let count = self
                .summary
                .unreadable
                .entry(Arc::clone(&event.item_type))
                .or_default();
            *count = count.saturating_add(1);
        })?;
        // NOTE(ts): A host id can outlive the process that used it: a host
        // restarted with a fixed id finds its earlier run's rows under its own
        // id and holds none of them. Only a row this process already holds is
        // its own write, and its copy is at least as new as the logged one.
        if event.source_id.as_deref() == Some(self.host_id.as_str()) && self.holds(item.as_ref()) {
            self.summary.own = self.summary.own.saturating_add(1);
            return Ok(());
        }
        if self.ctx.places(item.entity_type()) {
            self.placed.push(item);
            return Ok(());
        }
        let entity_type: Arc<str> = Arc::from(item.entity_type());
        let entries = self.batches.entry(Arc::clone(&entity_type)).or_default();
        entries.push((item.id(), item));
        if entries.len() >= STORE_BATCH {
            let full = std::mem::take(entries);
            self.store(&entity_type, full);
        }
        Ok(())
    }

    /// Say that the backend keeps the row `id` and does not hand it over. A
    /// backend that knows a row by a key of its own says so too when
    /// [`try_push`](Self::try_push) returns an error, because the row may not
    /// state its id.
    ///
    /// The row is then not absent: no other row is removed, changed or refused
    /// for want of it.
    pub fn leave(&mut self, entity_type: &str, id: &str, why: &NotLoaded) {
        self.ctx.registry.unloaded().leave(entity_type, id, why);
    }

    /// Say that the backend refuses every write of `entity_type`. Nothing is
    /// then created of it on behalf of another row.
    pub fn hold_type(&mut self, entity_type: &str) {
        self.ctx.registry.unloaded().hold(entity_type);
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

    fn store(&mut self, entity_type: &str, entries: Vec<Row>) {
        self.summary.loaded = self.summary.loaded.saturating_add(entries.len());
        let registry = &self.ctx.registry;
        let store = registry.get_or_create(entity_type);
        registry.step([entity_type], || store.insert_many(entries));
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
