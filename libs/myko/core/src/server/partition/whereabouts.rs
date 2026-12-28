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

use super::{Arc, AtomicU64, Item, MEventType, Mutex, Ordering, PartitionKey, Partitions, Weak};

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
pub(super) type Named = Option<PartitionKey>;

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
        self.versions
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
    }

    fn on_shelf<R>(&self, named: &Named, change: impl FnOnce(&mut Shelf) -> R) -> R {
        if let Some(shelf) = self.shelves.get(named) {
            return change(&mut shelf.lock());
        }
        let made = self.shelves.entry(named.clone()).or_insert_with(|| {
            Mutex::new(Shelf {
                version: self.next_version(),
                ..Shelf::default()
            })
        });
        change(&mut made.lock())
    }

    /// The rows that name this partition, and the version of the list.
    pub(super) fn rows(&self, named: &Named) -> (Vec<Item>, u64) {
        self.shelves
            .get(named)
            .map_or_else(Default::default, |shelf| {
                let kept = shelf.lock();
                (kept.rows.values().cloned().collect(), kept.version)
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

    /// Whether `item` is the newest row of its id and names this partition.
    pub(super) fn is_newest(&self, named: &Named, item: &Item) -> bool {
        self.shelves.get(named).is_some_and(|shelf| {
            shelf
                .lock()
                .rows
                .get(&(item.entity_type(), item.id()))
                .is_some_and(|newest| Arc::ptr_eq(newest, item))
        })
    }

    /// The partition that the row is in, or that it waits for. `None` when
    /// there is no such row, `Some(None)` when it names no partition.
    pub(super) fn place_of(&self, entity_type: &str, id: &str) -> Option<Named> {
        Some(self.places.get(entity_type)?.get(id)?.value().clone())
    }

    /// The row as its newest write left it.
    pub(super) fn newest(&self, entity_type: &'static str, id: &Arc<str>) -> Option<Item> {
        let named = self.place_of(entity_type, id)?;
        let row = (entity_type, Arc::clone(id));
        self.shelves.get(&named)?.lock().rows.get(&row).cloned()
    }

    /// [`newest`](Self::newest) of each of `rows`. A removal asks for all its
    /// rows, and most are in one partition. So its shelf is looked at once.
    pub(super) fn newest_of(&self, rows: &[Item]) -> Vec<Option<Item>> {
        let mut newest = Vec::with_capacity(rows.len());
        while let Some(first) = rows.get(newest.len()) {
            let holder = self
                .place_of(first.entity_type(), &first.id())
                .and_then(|named| self.shelves.get(&named));
            let found = newest.len();
            if let Some(holder) = &holder {
                let kept = holder.lock();
                let here = rows
                    .iter()
                    .skip(found)
                    .map_while(|row| kept.rows.get(&(row.entity_type(), row.id())).cloned());
                newest.extend(here.map(Some));
            }
            if newest.len() == found {
                newest.push(None);
            }
        }
        newest
    }

    /// Every row of `entity_type`, wherever it is.
    pub(super) fn of_type(&self, entity_type: &str) -> Vec<Item> {
        let Some((entity_type, places)) = self.places.get_key_value(entity_type) else {
            return Vec::new();
        };
        let ids: Vec<_> = places.iter().map(|place| Arc::clone(place.key())).collect();
        ids.iter()
            .filter_map(|id| self.newest(entity_type, id))
            .collect()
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

/// What a write leaves to do once its thread holds nothing of it any more.
pub(super) enum Later {
    /// The row has another place now, and `from` still shows it.
    TakeOut {
        from: PartitionKey,
        entity_type: &'static str,
        id: Arc<str>,
    },
    /// The routes of these rows are to be asked again.
    AskAgain(BTreeMap<&'static str, Vec<Arc<str>>>),
}

thread_local! {
    static LATER: RefCell<Vec<(Weak<Partitions>, Later)>> = const { RefCell::new(Vec::new()) };
    static WRITES: ThreadCell<usize> = const { ThreadCell::new(0) };
}

/// Do `what` when the outermost [`Moves`] of this thread ends. The caller holds
/// rows, or keeps a partition from closing.
pub(super) fn later(partitions: Weak<Partitions>, what: Later) {
    LATER.with(|later| later.borrow_mut().push((partitions, what)));
}

/// Stands around everything that writes in a partition. When the outermost one
/// ends, this thread holds nothing of the write any more, and does what is
/// [`Later`].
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
        for (partitions, what) in LATER.with(RefCell::take) {
            let Some(partitions) = partitions.upgrade() else {
                continue;
            };
            match what {
                Later::TakeOut {
                    from,
                    entity_type,
                    id,
                } => partitions.take_out(&from, entity_type, &id),
                Later::AskAgain(astray) => partitions.ask_again(astray),
            }
        }
    }
}
