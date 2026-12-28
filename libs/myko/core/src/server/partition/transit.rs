//! Writes that have their place in the store and are not in memory yet.
//!
//! A write that follows a shared one is applied later, on the partition's
//! thread, and gets its place in the store when it is made. Until it is
//! applied, memory shows the row as it was. So whoever writes the row next has
//! to know of it: before the new write the row is what the write on its way
//! leaves, not what memory shows.
//!
//! A write that is applied at once can come between. It has the later place,
//! so what is still on its way is older. It must not change memory any more
//! when it arrives.
//!
//! All of this is asked and changed while the row is held, see
//! [`StoreRegistry::hold_rows`](crate::store::StoreRegistry::hold_rows).

use std::collections::{HashMap, hash_map::Entry};

use super::{Arc, Item, MEventType, Mutex};
use crate::store::order::{Ordered, Place};

/// The writes on their way to one partition by the id of their row, oldest
/// first. Rows of different types can share an id.
pub struct Transit(Ordered<Mutex<HashMap<Arc<str>, Vec<Sent>>>>);

impl Default for Transit {
    fn default() -> Self {
        Self(Ordered::new(Place::Short, Mutex::default()))
    }
}

/// One write on its way.
struct Sent {
    item: Item,
    change: MEventType,
    /// A later write of the row is in memory already.
    is_late: bool,
}

/// What a write that is about to change memory finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// It was not on its way. It is applied where it was made.
    Direct,
    /// Nothing newer is in memory.
    InTime,
    /// A later write is in memory. This one changes nothing there.
    Late,
}

/// What a write leaves of its row.
pub enum Leaves {
    Row(Item),
    Nothing,
}

impl Leaves {
    pub(crate) fn into_row(self) -> Option<Item> {
        match self {
            Self::Row(row) => Some(row),
            Self::Nothing => None,
        }
    }
}

impl Transit {
    /// What the newest write on its way leaves of the row. `None` when memory
    /// has the newest one.
    pub(crate) fn leaves(&self, entity_type: &str, id: &Arc<str>) -> Option<Leaves> {
        Self::newest_leaves(self.0.take(Mutex::lock).get(id)?, entity_type)
    }

    /// What the newest writes on their way leave of the rows of a type that
    /// memory does not have so yet, by id.
    pub(crate) fn all_leave(&self, entity_type: &str) -> Vec<(Arc<str>, Leaves)> {
        self.0
            .take(Mutex::lock)
            .iter()
            .filter_map(|(id, sent)| {
                let leaves = Self::newest_leaves(sent, entity_type)?;
                Some((Arc::clone(id), leaves))
            })
            .collect()
    }

    /// What the newest of `sent` leaves of a row of the type.
    fn newest_leaves(sent: &[Sent], entity_type: &str) -> Option<Leaves> {
        let newest = sent
            .iter()
            .rfind(|sent| sent.item.entity_type() == entity_type)
            .filter(|newest| !newest.is_late)?;
        Some(match newest.change {
            MEventType::SET => Leaves::Row(Arc::clone(&newest.item)),
            MEventType::DEL => Leaves::Nothing,
        })
    }

    /// `item` has its place and is on its way.
    pub(crate) fn sent(&self, item: &Item, change: MEventType) {
        self.0
            .take(Mutex::lock)
            .entry(item.id())
            .or_default()
            .push(Sent {
                item: Arc::clone(item),
                change,
                is_late: false,
            });
    }

    /// A write of the row got its place now and changes memory at once, so
    /// all that is on its way is older.
    pub(crate) fn overtaken(&self, entity_type: &str, id: &Arc<str>) {
        let mut transit = self.0.take(Mutex::lock);
        for sent in transit.get_mut(id).into_iter().flatten() {
            sent.is_late |= sent.item.entity_type() == entity_type;
        }
    }

    /// `item` is about to change memory.
    pub(crate) fn arrives(&self, item: &Item) -> Arrival {
        let mut transit = self.0.take(Mutex::lock);
        let Entry::Occupied(mut row) = transit.entry(item.id()) else {
            return Arrival::Direct;
        };
        let place = row
            .get()
            .iter()
            .position(|sent| Arc::ptr_eq(&sent.item, item));
        let Some(place) = place else {
            return Arrival::Direct;
        };
        let sent = row.get_mut().remove(place);
        if row.get().is_empty() {
            row.remove();
        }
        drop(transit);
        if sent.is_late {
            Arrival::Late
        } else {
            Arrival::InTime
        }
    }
}
