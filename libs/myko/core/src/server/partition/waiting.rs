//! Rows that have their place in the log and that no partition shows yet.
//!
//! A row stays where it has what it stands on. A write that would take that
//! from a row is refused before it has its place in the log, see `ends.rs`.
//! From then on nothing refuses a row. One that lacks what it stands on waits
//! here, and it is there again when what it waits for is:
//!
//! - a row whose partition is not open, for that partition,
//! - an edge without an end beside it, for that end. This is so also when the
//!   end is an edge that waits.
//!
//! A row waits under the partition that it names. A later write of it takes it
//! off the list. What is locked here is short and calls nothing.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::atomic::{AtomicUsize, Ordering},
};

use super::{Arc, Item, Mutex, PartitionKey};
use crate::{
    graph::EntityRef,
    store::order::{Ordered, Place},
};

type RowKey = (&'static str, Arc<str>);

/// A partition, or none for a row that names none.
pub(super) type Named = Option<PartitionKey>;

#[derive(Default)]
struct Lot {
    rows: BTreeMap<RowKey, Item>,
    /// The ends that edges here wait for.
    ends: HashSet<EntityRef>,
    /// Whether one of them came since the edges were last looked at.
    has_come: bool,
}

#[derive(Default)]
struct Shelves {
    lots: BTreeMap<Named, Lot>,
    places: HashMap<RowKey, Named>,
}

impl Shelves {
    fn take(&mut self, row: &RowKey) -> Option<Item> {
        let named = self.places.remove(row)?;
        let lot = self.lots.get_mut(&named)?;
        let item = lot.rows.remove(row);
        if lot.rows.is_empty() {
            self.lots.remove(&named);
        }
        item
    }
}

pub(super) struct Waiting {
    /// How many rows wait, for the many writes that find none.
    count: AtomicUsize,
    shelves: Ordered<Mutex<Shelves>>,
}

impl Default for Waiting {
    fn default() -> Self {
        Self {
            count: AtomicUsize::default(),
            shelves: Ordered::new(Place::Short, Mutex::default()),
        }
    }
}

impl Waiting {
    fn with<R>(&self, change: impl FnOnce(&mut Shelves) -> R) -> R {
        let mut shelves = self.shelves.take(Mutex::lock);
        let changed = change(&mut shelves);
        self.count.store(shelves.places.len(), Ordering::Release);
        changed
    }

    pub(super) fn is_empty(&self) -> bool {
        self.count.load(Ordering::Acquire) == 0
    }

    /// `row` waits for the partition that it names and for `ends`.
    pub(super) fn put(&self, named: Named, row: &Item, ends: Vec<EntityRef>) {
        let key = (row.entity_type(), row.id());
        self.with(|shelves| {
            drop(shelves.take(&key));
            shelves.places.insert(key.clone(), named.clone());
            let lot = shelves.lots.entry(named).or_default();
            lot.rows.insert(key, Arc::clone(row));
            lot.ends.extend(ends);
        });
    }

    /// Everything that waits under `named`, which takes it.
    pub(super) fn take_all(&self, named: &Named) -> Vec<Item> {
        if self.is_empty() {
            return Vec::new();
        }
        self.with(|shelves| {
            let lot = shelves.lots.remove(named).unwrap_or_default();
            for row in lot.rows.keys() {
                shelves.places.remove(row);
            }
            lot.rows.into_values().collect()
        })
    }

    /// Takes `row` when it is the one that waits, and not a later one.
    pub(super) fn take(&self, row: &Item) -> bool {
        let key = (row.entity_type(), row.id());
        self.with(|shelves| {
            let named = shelves.places.get(&key);
            let waits = named
                .and_then(|named| shelves.lots.get(named)?.rows.get(&key))
                .is_some_and(|waiting| Arc::ptr_eq(waiting, row));
            waits && shelves.take(&key).is_some()
        })
    }

    /// The row was written, so what waits is not the newest.
    pub(super) fn written(&self, entity_type: &'static str, id: &Arc<str>) {
        if !self.is_empty() {
            self.with(|shelves| drop(shelves.take(&(entity_type, Arc::clone(id)))));
        }
    }

    pub(super) fn get(&self, entity_type: &str, id: &Arc<str>) -> Option<Item> {
        if self.is_empty() {
            return None;
        }
        let key = (entity_type, Arc::clone(id));
        self.with(|shelves| {
            let places: &HashMap<(&str, Arc<str>), Named> = &shelves.places;
            let named = places.get(&key)?;
            let rows: &BTreeMap<(&str, Arc<str>), Item> = &shelves.lots.get(named)?.rows;
            rows.get(&key).cloned()
        })
    }

    /// Notes which of `rows` are ends that an edge under `named` waits for.
    /// Returns whether one is.
    pub(super) fn came(&self, named: &Named, rows: &[Item]) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut shelves = self.shelves.take(Mutex::lock);
        let Some(lot) = shelves.lots.get_mut(named) else {
            return false;
        };
        let is_end = |row: &Item| {
            let end = EntityRef::new(row.entity_type(), row.id());
            lot.ends.contains(&end)
        };
        let has_come = !lot.ends.is_empty() && rows.iter().any(is_end);
        lot.has_come |= has_come;
        drop(shelves);
        has_come
    }

    /// Has the rows under `named` looked at, as if an end had come.
    pub(super) fn look_again(&self, named: &Named) {
        if let Some(lot) = self.shelves.take(Mutex::lock).lots.get_mut(named) {
            lot.has_come = true;
        }
    }

    /// The rows under `named`, when an end came since this was last asked.
    pub(super) fn to_look_at(&self, named: &Named) -> Vec<Item> {
        if self.is_empty() {
            return Vec::new();
        }
        self.with(|shelves| {
            let lot = shelves.lots.get_mut(named).filter(|lot| lot.has_come);
            lot.map_or_else(Vec::new, |lot| {
                lot.has_come = false;
                lot.rows.values().cloned().collect()
            })
        })
    }

    /// Every row that waits.
    pub(super) fn all(&self) -> Vec<Item> {
        if self.is_empty() {
            return Vec::new();
        }
        self.with(|shelves| {
            let lots = shelves.lots.values();
            lots.flat_map(|lot| lot.rows.values()).cloned().collect()
        })
    }
}
