//! Under which root each row sits.
//!
//! A store keeps private rows under the root of its owner. A row of a shared
//! type sits under the root that it belongs to: a row of a `shared(root)` type
//! under a root of its own, and a row of a `shared(below = field)` type under
//! the root of the row that the field names.
//!
//! | A write of | Goes |
//! | --- | --- |
//! | a local type, or one that says nothing | under the private root |
//! | a new row of a root type | under a new root, which the store founds for it |
//! | a row below a parent | under the root of the parent |
//! | a row that has a root | under that root |
//! | a row below a parent that the store does not have | nowhere: it is refused |
//! | a row that has a root, to a parent under another root | nowhere: it is refused |
//! | a row under a root that another principal owns | nowhere: it is refused |
//!
//! A row keeps its root for good, also when it is removed and when its type
//! says another kind later. A write is refused before it has a place in the
//! queue, so nothing waits behind one that cannot be written.
//!
//! # Rows from before
//!
//! A journal from before this has every row under the private root, also of
//! types that are shared now. Those rows stay where they are, and a row below
//! one of them goes under the private root with it. A start says how many
//! there are.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use myko::{
    item::{SharedAt, TypeKind, type_kind},
    wire::{MEvent, MEventType},
};
use myko_entry::ThingId;
use serde_json::Value;

/// The root a row sits under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Under {
    /// The root of the store's owner.
    Private,
    Thing(ThingId),
    /// A root that the store founds when it writes the first row under it.
    New(u64),
}

/// The root of each row that is not under the private root, and of each row
/// of a shared type that is.
#[derive(Default)]
pub struct Places {
    /// By the name of the type, then by the id.
    rows: HashMap<Arc<str>, HashMap<Arc<str>, Under>>,
    /// The roots that were new and are founded.
    founded: HashMap<u64, ThingId>,
    /// The roots that another principal owns. The store reads them and writes
    /// nothing under them.
    closed: HashSet<ThingId>,
    next: u64,
}

/// The rows that a batch places, before the batch has its place.
type Batch<'a> = HashMap<(&'a str, &'a str), Under>;

impl Places {
    /// Notes a row that the journal holds under a root.
    pub fn found(&mut self, ty: &Arc<str>, id: &Arc<str>, under: Under) {
        let rows = self.rows.entry(Arc::clone(ty)).or_default();
        rows.insert(Arc::clone(id), under);
    }

    /// Notes that a root that was new has its entry.
    pub fn founded(&mut self, new: u64, thing: ThingId) {
        self.founded.insert(new, thing);
    }

    /// Notes that the store writes nothing under `thing`.
    pub fn close(&mut self, thing: ThingId) {
        self.closed.insert(thing);
    }

    fn known(&self, under: Under) -> Under {
        match under {
            Under::New(new) => self.founded.get(&new).map_or(under, |id| Under::Thing(*id)),
            under => under,
        }
    }

    fn of(&self, batch: &Batch<'_>, ty: &str, id: &str) -> Option<Under> {
        let noted = || self.rows.get(ty)?.get(id);
        let under = batch.get(&(ty, id)).or_else(noted)?;
        Some(self.known(*under))
    }

    /// The root that each of `events` goes under, in their order. All of them
    /// have a root, or none is noted.
    ///
    /// A batch can name a parent after its child, so it is looked through
    /// until nothing more finds its parent.
    ///
    /// # Errors
    ///
    /// Returns which event has no root first, and why.
    pub fn place(&mut self, events: &[&MEvent]) -> Result<Vec<Under>, (usize, String)> {
        let mut placed: Vec<Option<Under>> = vec![None; events.len()];
        let mut batch = Batch::new();
        let mut next = self.next;
        let mut refused: BTreeMap<usize, String> = BTreeMap::new();
        loop {
            let mut moved = false;
            refused.clear();
            for (at, (event, place)) in events.iter().zip(placed.iter_mut()).enumerate() {
                if place.is_some() {
                    continue;
                }
                match self.one(&batch, event, next) {
                    Ok((under, is_noted)) => {
                        if under == Under::New(next) {
                            next = next.saturating_add(1);
                        }
                        if is_noted && let Some(id) = id_of(event) {
                            batch.insert((&*event.item_type, id), under);
                        }
                        *place = Some(under);
                        moved = true;
                    }
                    Err(why) => {
                        refused.insert(at, why);
                    }
                }
            }
            if refused.is_empty() {
                break;
            }
            if !moved && let Some(first) = refused.pop_first() {
                return Err(first);
            }
        }
        for ((ty, id), under) in batch {
            if !self.rows.contains_key(ty) {
                self.rows.insert(Arc::from(ty), HashMap::new());
            }
            if let Some(rows) = self.rows.get_mut(ty) {
                rows.insert(Arc::from(id), under);
            }
        }
        self.next = next;
        Ok(placed.into_iter().flatten().collect())
    }

    /// The root for one event, and whether the row is noted under it.
    fn one(&self, batch: &Batch<'_>, event: &MEvent, next: u64) -> Result<(Under, bool), String> {
        let ty = &event.item_type;
        // One without an id is refused for that.
        let Some(id) = id_of(event) else {
            return Ok((Under::Private, false));
        };
        let held = self.of(batch, ty, id);
        if let Some(Under::Thing(thing)) = held
            && self.closed.contains(&thing)
        {
            return Err(format!(
                "{ty} {id} is under a root that another principal owns, and this store does not \
                 write under it"
            ));
        }
        let at = match type_kind(ty) {
            TypeKind::Shared(at) if event.change_type != MEventType::DEL => at,
            // A row that is not there has no root, and its removal says so
            // under the private one.
            _ => return Ok((held.unwrap_or(Under::Private), false)),
        };
        let SharedAt::Below { parent, field } = at else {
            return Ok((held.unwrap_or(Under::New(next)), true));
        };
        let Some(parent_id) = event.item.get(field).and_then(Value::as_str) else {
            return Err(format!(
                "{ty} {id} is shared below a {parent}, and names none in `{field}`"
            ));
        };
        let Some(above) = self.of(batch, parent, parent_id) else {
            return Err(format!(
                "{ty} {id} is shared below {parent} {parent_id}, and the store has no such row. \
                 A row is under the root of its parent, so the parent is written first"
            ));
        };
        if let Under::Thing(thing) = above
            && self.closed.contains(&thing)
        {
            return Err(format!(
                "{ty} {id} would be under the root of {parent} {parent_id}, which another \
                 principal owns, and this store does not write under it"
            ));
        }
        match held {
            Some(held) if held != above => Err(format!(
                "{ty} {id} would move to {parent} {parent_id}, which is under another root. A \
                 row keeps its root. Remove the row and write a new one"
            )),
            _ => Ok((above, true)),
        }
    }
}

fn id_of(event: &MEvent) -> Option<&str> {
    event.item.get("id").and_then(Value::as_str)
}
