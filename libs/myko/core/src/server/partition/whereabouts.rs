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

use super::{
    Arc, AtomicU64, Item, MEventType, Mutex, Ordering, PartitionKey, Partitions, Weak,
};

type RowKey = (&'static str, Arc<str>);

/// The newest rows that name one partition, in memory or on their way there.
#[derive(Default)]
struct Shelf {
    rows: BTreeMap<RowKey, Item>,
    /// Another number whenever a row left for another partition, see
    /// [`Whereabouts::version`].
    version: u64,
}

/// A partition, or none for a row that names none.
type Named = Option<PartitionKey>;

/// Nobody keeps a shelf. It is looked up by its partition each time, and is
/// used while it is looked at, so an empty one can go at any time.
pub(super) struct Whereabouts {
    shelves: DashMap<Named, Mutex<Shelf>, ahash::RandomState>,
    /// The partition of each keyed row, by type and id.
    places: HashMap<&'static str, DashMap<Arc<str>, Named, ahash::RandomState>>,
    versions: AtomicU64,
}

impl Whereabouts {
    pub(super) fn new(keyed: impl Iterator<Item = &'static str>) -> Self {
        Self {
            shelves: DashMap::with_hasher(ahash::RandomState::new()),
            places: keyed
                .map(|ty| (ty, DashMap::with_hasher(ahash::RandomState::new())))
                .collect(),
            versions: AtomicU64::new(0),
        }
    }

    fn next_version(&self) -> u64 {
        self.versions.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    fn on_shelf<R>(&self, named: &Named, change: impl FnOnce(&mut Shelf) -> R) -> R {
        if let Some(shelf) = self.shelves.get(named) {
            return change(&mut shelf.lock());
        }
        let shelf = self.shelves.entry(named.clone()).or_insert_with(|| {
            Mutex::new(Shelf {
                version: self.next_version(),
                ..Shelf::default()
            })
        });
        change(&mut shelf.lock())
    }

    /// The rows that name this partition, and the version of the list.
    pub(super) fn rows(&self, named: &Named) -> (Vec<Item>, u64) {
        self.shelves
            .get(named)
            .map_or_else(Default::default, |shelf| {
                let shelf = shelf.lock();
                (shelf.rows.values().cloned().collect(), shelf.version)
            })
    }

    /// A number that is another one once a row of the partition left for
    /// another, and once the list was dropped or made. 0 when there is none.
    pub(super) fn version(&self, named: &Named) -> u64 {
        self.shelves
            .get(named)
            .map_or(0, |shelf| shelf.lock().version)
    }

    /// A write of `item` in the partition `named` has its place in the store.
    /// The row is held. Returns the partition that the row was in, when that is
    /// another one: it has a copy to take out.
    pub(super) fn wrote(
        &self,
        named: &Named,
        item: &Item,
        change: MEventType,
    ) -> Option<PartitionKey> {
        let places = self.places.get(item.entity_type())?;
        let row = (item.entity_type(), item.id());
        let before = match change {
            MEventType::SET => {
                let is_new = self.on_shelf(named, |shelf| {
                    shelf.rows.insert(row.clone(), Arc::clone(item)).is_none()
                });
                if !is_new {
                    return None;
                }
                places.insert(item.id(), named.clone())
            }
            MEventType::DEL => {
                self.on_shelf(named, |shelf| shelf.rows.remove(&row));
                places.remove(&item.id()).map(|(_, before)| before)
            }
        };
        let before = before.filter(|before| before != named)?;
        self.on_shelf(&before, |shelf| {
            shelf.rows.remove(&row);
            shelf.version = self.next_version();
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
        self.shelves
            .remove_if(named, |_, shelf| shelf.lock().rows.is_empty());
    }

    /// Every row that waits: its partition is not one of those `is_open` says
    /// yes to.
    pub(super) fn waiting(&self, is_open: impl Fn(&PartitionKey) -> bool) -> Vec<Item> {
        self.shelves
            .iter()
            .filter(|shelf| shelf.key().as_ref().is_none_or(|key| !is_open(key)))
            .flat_map(|shelf| shelf.lock().rows.values().cloned().collect::<Vec<_>>())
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
