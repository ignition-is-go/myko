//! Under which root a write goes.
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
//! | a new row whose field for the parent can be empty, and is | under the private root |
//! | a row that has a root, whose field for the parent is empty now | nowhere: it is refused |
//! | a row that has a root | under that root |
//! | a row below a parent that the store does not have | nowhere: it is refused |
//! | a new row below a parent that was removed | nowhere: it is refused |
//! | a row that has a root, to a parent under another root | nowhere: it is refused |
//! | a row that goes with one under another root | nowhere: it is refused |
//! | a row under a root that another principal owns | under that root when a grant lets this node write the type there, and else nowhere: it is refused |
//!
//! A row keeps its root for good, also when it is removed. A write is refused
//! before it has a place in the queue, so one that was taken is not refused
//! later.
//!
//! # Where a row is
//!
//! [`crate::counts`] says it of every row that is in the journal. The writes
//! that have a place in the queue and no entry yet are here, until they have
//! one.
//!
//! # Rows that go together
//!
//! A relation can remove one row with another, see [`myko::item::goes_with`].
//! Both are under one root then, because a node that holds a root holds all
//! of it. A row can name one that is not there yet. That one has to come under
//! the same root.
//!
//! # Rows from before
//!
//! A journal from before this has every row under the private root, also of
//! types that are shared now. Those rows stay where they are, and a row below
//! one of them goes under the private root with it. A start says how many
//! there are.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
};

use myko::{
    item::{SharedAt, TypeKind, goes_with, goes_with_others, item_origin, type_kind},
    wire::{MEvent, MEventType},
};
use myko_entry::{Root, ThingId};
use serde_json::Value;

use crate::counts::{Counts, RowKey};

/// The root a row sits under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Under {
    /// The root of the store's owner.
    Private,
    Thing(ThingId),
    /// A root that the store founds when it writes the first row under it.
    New(u64),
}

impl From<Root> for Under {
    fn from(root: Root) -> Self {
        match root {
            Root::Principal(_) => Self::Private,
            Root::Thing(thing) => Self::Thing(thing),
        }
    }
}

/// A row as the writes that have a place leave it.
#[derive(Debug, Clone)]
struct Waits {
    under: Under,
    removed: bool,
    parent: Option<Arc<str>>,
    /// The place of the last of them.
    last: u64,
}

/// The rows of shared types that writes in the queue change.
#[derive(Default)]
pub struct Places {
    waiting: HashMap<RowKey, Waits>,
    /// The place of each of those writes, with its row.
    order: VecDeque<(u64, RowKey)>,
    /// The roots that were new and are founded.
    founded: HashMap<u64, ThingId>,
    next: u64,
    /// Each row that is not here and that others go with, with those and their
    /// root.
    awaited: HashMap<RowKey, HashMap<RowKey, Under>>,
    /// The same the other way around.
    awaits: HashMap<RowKey, Vec<RowKey>>,
}

/// Where the events of one batch go. Nothing is noted of it yet.
pub struct Placement {
    /// The root of each event, in their order.
    pub under: Vec<Under>,
    rows: HashMap<RowKey, Waits>,
    /// The rows of the batch that go with others, and those of the others
    /// that are not here.
    names: Vec<(RowKey, Under, Vec<RowKey>)>,
    next: u64,
}

/// What is looked at to place a batch.
struct Looks<'a> {
    places: &'a Places,
    counts: &'a Counts,
    events: &'a [&'a MEvent],
    /// Every event of each row of a shared type, by its index.
    of_row: HashMap<RowKey, Vec<usize>>,
    rows: HashMap<RowKey, Waits>,
    next: u64,
}

impl Places {
    /// Notes that a root that was new has its entry.
    pub fn founded(&mut self, new: u64, thing: ThingId) {
        self.founded.insert(new, thing);
    }

    fn known(&self, under: Under) -> Under {
        match under {
            Under::New(new) => self.founded.get(&new).map_or(under, |id| Under::Thing(*id)),
            under => under,
        }
    }

    /// Lets go of every write up to `place`. The journal has them now, or the
    /// node refused them.
    pub fn release(&mut self, place: u64) {
        while self.order.front().is_some_and(|(at, _)| *at <= place) {
            if let Some((_, row)) = self.order.pop_front()
                && self.waiting.get(&row).is_some_and(|row| row.last <= place)
            {
                self.waiting.remove(&row);
            }
        }
    }

    /// Whether a write of the row is in the queue.
    pub fn waits(&self, row: &RowKey) -> bool {
        self.waiting.contains_key(row)
    }

    /// Notes the rows that a stored row goes with and that are not here.
    pub fn awaits(&mut self, counts: &Counts, row: RowKey, value: &Value) {
        let Some(under) = counts.home(&row).map(Under::from) else {
            return;
        };
        let names = goes_with(&row.0, value).into_iter();
        let names = names.map(|named| (named.entity_type, named.id));
        let missing: Vec<RowKey> = names.filter(|named| counts.home(named).is_none()).collect();
        self.name(row, under, missing);
    }

    /// Where a row is, as the queue and the journal have it.
    pub fn home(&self, counts: &Counts, row: &RowKey) -> Option<Under> {
        self.waiting.get(row).map_or_else(
            || counts.home(row).map(Under::from),
            |waits| Some(self.known(waits.under)),
        )
    }

    /// Whether another principal owns the root, and no grant lets this store
    /// write rows of the type `ty` under it.
    pub fn is_closed(counts: &Counts, under: Under, ty: &str) -> bool {
        matches!(under, Under::Thing(thing) if !counts.writes(&Root::Thing(thing), ty))
    }

    fn name(&mut self, row: RowKey, under: Under, missing: Vec<RowKey>) {
        self.forget_names(&row);
        for named in &missing {
            let by = self.awaited.entry(named.clone()).or_default();
            by.insert(row.clone(), under);
        }
        if !missing.is_empty() {
            self.awaits.insert(row, missing);
        }
    }

    fn forget_names(&mut self, row: &RowKey) {
        for named in self.awaits.remove(row).into_iter().flatten() {
            if let Some(by) = self.awaited.get_mut(&named) {
                by.remove(row);
                if by.is_empty() {
                    self.awaited.remove(&named);
                }
            }
        }
    }

    /// The root that each of `events` goes under. All of them have one, or
    /// this is an error.
    ///
    /// A batch can name a parent after its child, so it is looked through
    /// until nothing more finds its parent.
    ///
    /// # Errors
    ///
    /// Returns which event has no root first, and why.
    pub fn look(&self, counts: &Counts, events: &[&MEvent]) -> Result<Placement, (usize, String)> {
        let mut looks = Looks {
            places: self,
            counts,
            events,
            of_row: HashMap::new(),
            rows: HashMap::new(),
            next: self.next,
        };
        for (at, event) in events.iter().enumerate() {
            if let Some(row) = shared_row(event) {
                looks.of_row.entry(row).or_default().push(at);
            }
        }
        let under = looks.place()?;
        let names = looks.names(&under)?;
        Ok(Placement {
            under,
            rows: looks.rows,
            names,
            next: looks.next,
        })
    }

    /// Notes what [`Self::look`] found, for a batch that is queued at `place`.
    pub fn take(&mut self, placement: Placement, place: u64) {
        let Placement {
            rows, names, next, ..
        } = placement;
        self.next = next;
        for (row, mut waits) in rows {
            waits.last = place;
            self.awaited.remove(&row);
            if waits.removed {
                self.forget_names(&row);
            }
            self.order.push_back((place, row.clone()));
            self.waiting.insert(row, waits);
        }
        for (row, under, missing) in names {
            self.name(row, under, missing);
        }
    }
}

impl Looks<'_> {
    fn place(&mut self) -> Result<Vec<Under>, (usize, String)> {
        let events = self.events;
        let mut placed: Vec<Option<Under>> = vec![None; events.len()];
        let mut refused: BTreeMap<usize, String> = BTreeMap::new();
        loop {
            let mut moved = false;
            refused.clear();
            for (at, (event, place)) in events.iter().zip(placed.iter_mut()).enumerate() {
                if place.is_some() {
                    continue;
                }
                match self.one(at, event) {
                    Ok(under) => {
                        *place = Some(under);
                        moved = true;
                    }
                    Err(why) => {
                        refused.insert(at, why);
                    }
                }
            }
            if refused.is_empty() {
                return Ok(placed.into_iter().flatten().collect());
            }
            if !moved && let Some(first) = refused.pop_first() {
                return Err(first);
            }
        }
    }

    /// Where the row is, as the batch, the queue and the journal have it.
    fn home(&self, row: &RowKey) -> Option<Under> {
        self.rows.get(row).map_or_else(
            || self.places.home(self.counts, row),
            |noted| Some(self.places.known(noted.under)),
        )
    }

    /// Whether the event at `at` finds the row removed, or not there.
    fn is_gone(&self, row: &RowKey, at: usize) -> bool {
        let in_batch = self.of_row.get(row).into_iter().flatten();
        let before = in_batch.take_while(|index| **index < at).last();
        if let Some(event) = before.and_then(|index| self.events.get(*index)) {
            return event.change_type == MEventType::DEL;
        }
        self.places.waiting.get(row).map_or_else(
            || self.counts.home(row).is_none() || self.counts.is_removed(row),
            |waits| waits.removed,
        )
    }

    /// Whether the batch writes the row after `at`.
    fn comes_later(&self, row: &RowKey, at: usize) -> bool {
        let mut in_batch = self.of_row.get(row).into_iter().flatten();
        in_batch.any(|index| {
            let event = self.events.get(*index);
            *index > at && event.is_some_and(|event| event.change_type == MEventType::SET)
        })
    }

    fn parent_of(&self, row: &RowKey) -> Option<Arc<str>> {
        let noted = self.rows.get(row).or_else(|| self.places.waiting.get(row));
        let parent = noted.and_then(|noted| noted.parent.clone());
        parent.or_else(|| self.counts.parent_of(row))
    }

    fn is_closed(&self, under: Under, ty: &str) -> bool {
        Places::is_closed(self.counts, under, ty)
    }

    /// Refuses a row of a package that the owner of the root has given no
    /// level there. The store's own thread would refuse it too, after the
    /// server had the row.
    fn or_unopened(&self, under: Under, ty: &str, id: &str) -> Result<(), String> {
        let (Under::Thing(thing), Some(origin)) = (under, item_origin(ty)) else {
            return Ok(());
        };
        if !self.counts.is_unopened(&Root::Thing(thing), origin.package) {
            return Ok(());
        }
        Err(format!(
            "{ty} {id} would be under a root that another principal owns, and its owner has not \
             opened the root for the package {}. Only the owner does that, by a build that has \
             the package",
            origin.package
        ))
    }

    fn note(&mut self, row: RowKey, under: Under, event: &MEvent, parent: Option<Arc<str>>) {
        let waits = Waits {
            under,
            removed: event.change_type == MEventType::DEL,
            parent,
            last: 0,
        };
        self.rows.insert(row, waits);
    }

    /// The root for one event.
    fn one(&mut self, at: usize, event: &MEvent) -> Result<Under, String> {
        // One without an id is refused for that.
        let Some(row) = shared_row(event) else {
            return Ok(Under::Private);
        };
        let (ty, id) = &row;
        let TypeKind::Shared(kind) = type_kind(ty) else {
            return Ok(Under::Private);
        };
        let held = self.home(&row);
        if held.is_some_and(|held| self.is_closed(held, ty)) {
            return Err(format!(
                "{ty} {id} is under a root that another principal owns, and this store does not \
                 write under it. A grant to write {ty} there would let it"
            ));
        }
        if let Some(held) = held {
            self.or_unopened(held, ty, id)?;
        }
        if event.change_type == MEventType::DEL {
            // A row that is not there has no root, and its removal says so
            // under the private one.
            let Some(held) = held else {
                return Ok(Under::Private);
            };
            let parent = self.parent_of(&row);
            self.note(row, held, event, parent);
            return Ok(held);
        }
        let SharedAt::Below {
            parent,
            field,
            optional,
        } = kind
        else {
            let under = held.unwrap_or(Under::New(self.next));
            if under == Under::New(self.next) {
                self.next = self.next.saturating_add(1);
            }
            self.note(row, under, event, None);
            return Ok(under);
        };
        let Some(parent_id) = event.item.get(field).and_then(Value::as_str) else {
            if !optional {
                return Err(format!(
                    "{ty} {id} is shared below a {parent}, and names none in `{field}`"
                ));
            }
            // A row with no parent is under no root that is shared.
            if held.is_some_and(|held| held != Under::Private) {
                return Err(format!(
                    "{ty} {id} names no {parent} in `{field}` any more, and so would move from \
                     the root of its {parent} to this server's own. A row keeps its root. Remove \
                     the row and write a new one"
                ));
            }
            self.note(row, Under::Private, event, None);
            return Ok(Under::Private);
        };
        let above_row: RowKey = (parent.into(), parent_id.into());
        let Some(above) = self.home(&above_row) else {
            return Err(format!(
                "{ty} {id} is shared below {parent} {parent_id}, and the store has no such row. \
                 A row is under the root of its parent, so the parent is written first"
            ));
        };
        if self.is_closed(above, ty) {
            return Err(format!(
                "{ty} {id} would be under the root of {parent} {parent_id}, which another \
                 principal owns, and this store does not write under it. A grant to write {ty} \
                 there would let it"
            ));
        }
        self.or_unopened(above, ty, id)?;
        if held.is_some_and(|held| held != above) {
            return Err(format!(
                "{ty} {id} would move to {parent} {parent_id}, which is under another root. A \
                 row keeps its root, and whoever reads the old root would go on reading the \
                 row. Remove the row and write a new one"
            ));
        }
        // NOTE(ts): a removal takes the rows below along one after the other,
        // and can change one of them before it comes to it. So a row that is
        // there already can be written.
        let stays = !self.is_gone(&row, at)
            && self
                .parent_of(&row)
                .is_none_or(|before| *before == *parent_id);
        if !stays && self.is_gone(&above_row, at) && !self.comes_later(&above_row, at) {
            return Err(format!(
                "{ty} {id} would be below {parent} {parent_id}, which was removed"
            ));
        }
        self.note(row, above, event, Some(parent_id.into()));
        Ok(above)
    }

    /// Checks that each row is under one root with those that it goes with.
    #[allow(clippy::type_complexity, reason = "the names of a placement, once")]
    fn names(&self, under: &[Under]) -> Result<Vec<(RowKey, Under, Vec<RowKey>)>, (usize, String)> {
        let mut names = Vec::new();
        for (at, (event, under)) in self.events.iter().zip(under).enumerate() {
            if event.change_type == MEventType::DEL {
                continue;
            }
            let Some(row) = shared_row(event) else {
                continue;
            };
            let (ty, id) = &row;
            let awaited = self.places.awaited.get(&row).into_iter().flatten();
            for ((by, by_id), root) in awaited {
                if self.places.known(*root) != *under
                    && !self.rows.contains_key(&(by.clone(), by_id.clone()))
                {
                    return Err((
                        at,
                        format!(
                            "{by} {by_id} goes with {ty} {id}, and is under another root. Rows \
                             that are removed together are under one root"
                        ),
                    ));
                }
            }
            if !goes_with_others(ty) {
                continue;
            }
            let mut missing = Vec::new();
            for named in goes_with(ty, &event.item) {
                let row_named: RowKey = (named.entity_type, named.id);
                match self.home(&row_named) {
                    None => missing.push(row_named),
                    Some(root) if root != *under => {
                        return Err((
                            at,
                            format!(
                                "{ty} {id} goes with {} {}, which is under another root. Rows \
                                 that are removed together are under one root",
                                row_named.0, row_named.1
                            ),
                        ));
                    }
                    Some(_) => {}
                }
            }
            names.push((row, *under, missing));
        }
        Ok(names)
    }
}

/// The row of an event, when its type is shared and it has an id.
fn shared_row(event: &MEvent) -> Option<RowKey> {
    let is_shared = matches!(type_kind(&event.item_type), TypeKind::Shared(_));
    let id = event.item.get("id").and_then(Value::as_str)?;
    is_shared.then(|| (Arc::clone(&event.item_type), id.into()))
}
