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
use crate::graph::EntityRef;

type RowKey = (&'static str, Arc<str>);

/// A partition, or none for a row that names none.
pub(super) type Named = Option<PartitionKey>;

#[derive(Default)]
struct Shelf {
    rows: BTreeMap<RowKey, Item>,
    /// The ends that edges here wait for.
    ends: HashSet<EntityRef>,
    /// Whether one of them came since the edges were last looked at.
    has_come: bool,
}

#[derive(Default)]
struct Shelves {
    shelves: BTreeMap<Named, Shelf>,
    places: HashMap<RowKey, Named>,
}

impl Shelves {
    fn take(&mut self, row: &RowKey) -> Option<Item> {
        let named = self.places.remove(row)?;
        let shelf = self.shelves.get_mut(&named)?;
        let item = shelf.rows.remove(row);
        if shelf.rows.is_empty() {
            self.shelves.remove(&named);
        }
        item
    }
}

#[derive(Default)]
pub(super) struct Waiting {
    /// How many rows wait, for the many writes that find none.
    count: AtomicUsize,
    shelves: Mutex<Shelves>,
}

impl Waiting {
    fn change<R>(&self, change: impl FnOnce(&mut Shelves) -> R) -> R {
        let mut shelves = self.shelves.lock();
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
        self.change(|shelves| {
            drop(shelves.take(&key));
            shelves.places.insert(key.clone(), named.clone());
            let shelf = shelves.shelves.entry(named).or_default();
            shelf.rows.insert(key, Arc::clone(row));
            shelf.ends.extend(ends);
        });
    }

    /// Everything that waits under `named`, which takes it.
    pub(super) fn take_all(&self, named: &Named) -> Vec<Item> {
        if self.is_empty() {
            return Vec::new();
        }
        self.change(|shelves| {
            let shelf = shelves.shelves.remove(named).unwrap_or_default();
            for row in shelf.rows.keys() {
                shelves.places.remove(row);
            }
            shelf.rows.into_values().collect()
        })
    }

    /// Takes `row` when it is the one that waits, and not a later one.
    pub(super) fn take(&self, row: &Item) -> bool {
        let key = (row.entity_type(), row.id());
        self.change(|shelves| {
            let named = shelves.places.get(&key);
            let waits = named
                .and_then(|named| shelves.shelves.get(named)?.rows.get(&key))
                .is_some_and(|waiting| Arc::ptr_eq(waiting, row));
            waits && shelves.take(&key).is_some()
        })
    }

    /// The row was written, so what waits is not the newest.
    pub(super) fn written(&self, entity_type: &'static str, id: &Arc<str>) {
        if !self.is_empty() {
            self.change(|shelves| drop(shelves.take(&(entity_type, Arc::clone(id)))));
        }
    }

    pub(super) fn get(&self, entity_type: &str, id: &Arc<str>) -> Option<Item> {
        if self.is_empty() {
            return None;
        }
        let key = (entity_type, Arc::clone(id));
        let shelves = self.shelves.lock();
        let places: &HashMap<(&str, Arc<str>), Named> = &shelves.places;
        let named = places.get(&key)?;
        let rows: &BTreeMap<(&str, Arc<str>), Item> = &shelves.shelves.get(named)?.rows;
        rows.get(&key).cloned()
    }

    /// Notes which of `rows` are ends that an edge under `named` waits for.
    /// Returns whether one is.
    pub(super) fn came(&self, named: &Named, rows: &[Item]) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut shelves = self.shelves.lock();
        let Some(shelf) = shelves.shelves.get_mut(named) else {
            return false;
        };
        let is_end = |row: &Item| {
            let end = EntityRef::new(row.entity_type(), row.id());
            shelf.ends.contains(&end)
        };
        let has_come = !shelf.ends.is_empty() && rows.iter().any(is_end);
        shelf.has_come |= has_come;
        has_come
    }

    /// Has the rows under `named` looked at, as if an end had come.
    pub(super) fn look_again(&self, named: &Named) {
        if let Some(shelf) = self.shelves.lock().shelves.get_mut(named) {
            shelf.has_come = true;
        }
    }

    /// The rows under `named`, when an end came since this was last asked.
    pub(super) fn to_look_at(&self, named: &Named) -> Vec<Item> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut shelves = self.shelves.lock();
        match shelves.shelves.get_mut(named) {
            Some(shelf) if shelf.has_come => {
                shelf.has_come = false;
                shelf.rows.values().cloned().collect()
            }
            _ => Vec::new(),
        }
    }

    /// Every row that waits.
    pub(super) fn all(&self) -> Vec<Item> {
        if self.is_empty() {
            return Vec::new();
        }
        let shelves = self.shelves.lock();
        let rows = shelves
            .shelves
            .values()
            .flat_map(|shelf| shelf.rows.values());
        rows.cloned().collect()
    }
}
