//! Where each keyed row is, for every partition of a server, open or not.
//!
//! A keyed row names its partition. While that partition is open the row is in
//! its store. While it is not, the row waits here. The list also knows which
//! partition a row is in, so a row that comes to name another partition is
//! taken out of the one that it was in.
//!
//! Both are changed while the row is held, in the hold that gives the write
//! its place in the store. See
//! [`StoreRegistry::hold_rows`](crate::store::StoreRegistry::hold_rows).
//! What is locked here is short and calls nothing.
//!
//! A row is one `Arc`, shared with the store of its partition.

use std::{
    cell::{Cell as ThreadCell, RefCell},
    collections::{BTreeMap, HashMap},
};

use dashmap::DashMap;

use super::{Arc, Item, MEventType, Mutex, PartitionKey, Partitions, Weak};

type RowKey = (&'static str, Arc<str>);

/// The newest rows that name one partition, in memory or on their way there.
pub struct Shelf {
    named: Named,
    shelved: Mutex<Shelved>,
}

#[derive(Default)]
struct Shelved {
    rows: BTreeMap<RowKey, Item>,
    /// How many rows left for another partition.
    departed: u64,
    /// The list has another shelf for the partition now.
    is_stale: bool,
}

/// A partition, or none for a row that names none.
type Named = Option<PartitionKey>;

impl Shelf {
    fn new(named: Named) -> Arc<Self> {
        Arc::new(Self {
            named,
            shelved: Mutex::default(),
        })
    }

    pub(super) const fn key(&self) -> Option<&PartitionKey> {
        self.named.as_ref()
    }

    /// The rows, and a number that changes when one of them leaves.
    pub(super) fn rows(&self) -> (Vec<Item>, u64) {
        let shelved = self.shelved.lock();
        (shelved.rows.values().cloned().collect(), shelved.departed)
    }

    pub(super) fn departed(&self) -> u64 {
        self.shelved.lock().departed
    }
}

pub(super) struct Whereabouts {
    shelves: DashMap<Named, Arc<Shelf>, ahash::RandomState>,
    /// The partition of each keyed row, by type and id.
    places: HashMap<&'static str, DashMap<Arc<str>, Named, ahash::RandomState>>,
}

impl Whereabouts {
    pub(super) fn new(keyed: impl Iterator<Item = &'static str>) -> Self {
        Self {
            shelves: DashMap::with_hasher(ahash::RandomState::new()),
            places: keyed
                .map(|ty| (ty, DashMap::with_hasher(ahash::RandomState::new())))
                .collect(),
        }
    }

    pub(super) fn shelf(&self, named: &Named) -> Arc<Shelf> {
        if let Some(shelf) = self.shelves.get(named) {
            return Arc::clone(&shelf);
        }
        let shelf = self.shelves.entry(named.clone());
        Arc::clone(&shelf.or_insert_with(|| Shelf::new(named.clone())))
    }

    fn on_shelf<R>(&self, shelf: &Shelf, change: impl FnOnce(&mut Shelved) -> R) -> R {
        let mut shelved = shelf.shelved.lock();
        if !shelved.is_stale {
            return change(&mut shelved);
        }
        drop(shelved);
        loop {
            let shelf = self.shelf(&shelf.named);
            let mut shelved = shelf.shelved.lock();
            if !shelved.is_stale {
                return change(&mut shelved);
            }
        }
    }

    /// A write of `item` in the partition of `shelf` has its place in the
    /// store. The row is held. Returns the partition that the row was in, when that is
    /// another one: it has a copy to take out.
    pub(super) fn wrote(
        &self,
        shelf: &Shelf,
        item: &Item,
        change: MEventType,
    ) -> Option<PartitionKey> {
        let places = self.places.get(item.entity_type())?;
        let row = (item.entity_type(), item.id());
        let before = match change {
            MEventType::SET => {
                let is_new = self.on_shelf(shelf, |shelved| {
                    shelved.rows.insert(row.clone(), Arc::clone(item)).is_none()
                });
                if !is_new {
                    return None;
                }
                places.insert(item.id(), shelf.named.clone())
            }
            MEventType::DEL => {
                self.on_shelf(shelf, |shelved| shelved.rows.remove(&row));
                places.remove(&item.id()).map(|(_, before)| before)
            }
        };
        let before = before.filter(|before| *before != shelf.named)?;
        self.on_shelf(&self.shelf(&before), |shelved| {
            shelved.rows.remove(&row);
            shelved.departed = shelved.departed.wrapping_add(1);
        });
        before
    }

    /// The partition that the row is in, or that it waits for. `None` when
    /// there is no such row, `Some(None)` when it names no partition.
    pub(super) fn place_of(&self, entity_type: &str, id: &str) -> Option<Named> {
        Some(self.places.get(entity_type)?.get(id)?.value().clone())
    }

    /// Drop the shelf of `named` when nothing is on it, so that partitions
    /// that come and go leave nothing behind.
    pub(super) fn forget_empty(&self, named: &Named) {
        drop(self.shelves.remove_if(named, |_, shelf| {
            let mut shelved = shelf.shelved.lock();
            shelved.is_stale = shelved.rows.is_empty();
            shelved.is_stale
        }));
    }

    /// Every row that waits: its partition is not one of those `is_open` says
    /// yes to.
    pub(super) fn waiting(&self, is_open: impl Fn(&PartitionKey) -> bool) -> Vec<Item> {
        self.shelves
            .iter()
            .filter(|shelf| shelf.key().as_ref().is_none_or(|key| !is_open(key)))
            .flat_map(|shelf| shelf.value().rows().0)
            .collect()
    }
}

/// A row that has another place now, and the partition that still shows it.
struct Moved {
    partitions: Weak<Partitions>,
    from: PartitionKey,
    entity_type: &'static str,
    id: Arc<str>,
}

thread_local! {
    static MOVED: RefCell<Vec<Moved>> = const { RefCell::new(Vec::new()) };
    static WRITES: ThreadCell<usize> = const { ThreadCell::new(0) };
}

/// Note that `from` has a copy to take out. The caller holds the row and maybe
/// more, so it is taken out when the outermost [`Moves`] of this thread ends.
pub(super) fn moved_from(
    partitions: Weak<Partitions>,
    from: PartitionKey,
    entity_type: &'static str,
    id: Arc<str>,
) {
    MOVED.with(|moved| {
        moved.borrow_mut().push(Moved {
            partitions,
            from,
            entity_type,
            id,
        });
    });
}

/// Stands around everything that writes in a partition. When the outermost one
/// ends, this thread holds nothing of the write any more, and the copies of the
/// rows that moved are taken out.
pub(super) struct Moves(());

impl Moves {
    pub(super) fn begin() -> Self {
        WRITES.with(|writes| writes.set(writes.get().saturating_add(1)));
        Self(())
    }
}

impl Drop for Moves {
    fn drop(&mut self) {
        let is_last = WRITES.with(|writes| {
            writes.set(writes.get().saturating_sub(1));
            writes.get() == 0
        });
        if !is_last {
            return;
        }
        for moved in MOVED.with(RefCell::take) {
            if let Some(partitions) = moved.partitions.upgrade() {
                partitions.take_out(&moved.from, moved.entity_type, &moved.id);
            }
        }
    }
}
