//! Under which root a write goes.
//!
//! A store keeps private rows under the root of its owner. A row of a type
//! that the securable tree leads to a root type for (see
//! [`myko::item::kind`](mod@myko::item::kind)) sits under the root of the
//! securable row that its fields lead to. That is found once, when the
//! owner first writes the row, from the row as it is then. No write is
//! refused for where its row would go.
//!
//! | A write of | Goes |
//! | --- | --- |
//! | a type that leads to no root type | under the private root |
//! | a new row whose parents are under one root | under that root |
//! | a new row of a root type that names no parent under a root | under a new root, which the store founds for it |
//! | another new row that names no parent, one that the store does not have, or parents under different roots | under the private root |
//! | a row that has a root | under that root, whatever it names now |
//! | a row under a root that a node of another principal holds, whose parents are not under that root any more | nowhere: it is refused |
//! | a row under a root that another principal owns | under that root when a grant lets this node write the type there, and else nowhere: it is refused |
//!
//! A parent under the private root decides nothing, so a row with one parent
//! there and one under a root goes under that root.
//!
//! A row keeps its root for good, also when it is removed. A write is refused
//! before it has a place in the queue, so one that was taken is not refused
//! later.
//!
//! # Rows that were outside their root
//!
//! While only nodes of the owner hold a root, a row under it can name a
//! parent outside it, or none. The entry of that write stays under the root.
//! Whoever is given the root gets every entry under it, so the root is not
//! given to a node of another principal then. [`Counts::astray`] finds such
//! rows in the journal and [`Places::astray`] in the queue. The store asks
//! both under the lock that a write takes its place under, and notes the
//! root as lent there. So the first grant of a root and a write that moves a
//! row have one order.
//!
//! # Where a row is
//!
//! [`crate::counts`] says it of every row that is in the journal. The writes
//! that have a place in the queue and no entry yet are here, until they have
//! one.
//!
//! # Rows that stay behind
//!
//! A row that was written before its parent, or with none, is under the
//! private root and stays there. When its parents are under one root later,
//! whoever is given that root does not get the row. [`Places::behind`] counts
//! such rows by type, as each write and the start find them, and the first
//! one of a type is logged. A row whose parent comes after it, from this
//! server or from another one, is counted when the parent has its root
//! ([`Places::came_late`]).
//!
//! # Rows from before
//!
//! A journal from before this has every row under the private root. Those
//! rows stay where they are, and are counted the same way.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
};

use myko::{
    item::{AnyItem, SharedAt, TypeKind, item_origin, lookup_item_registration, type_kind, ways},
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
    /// The place of the last of them.
    last: u64,
    /// Whether one of them leaves the row with no parent under its root, or
    /// with one under another root. See [`Places::astray`].
    is_astray: bool,
}

/// Where the parents that a row names are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Led {
    /// It names none, or only parents under the private root.
    Nowhere,
    /// It names none under a root, and one that the store does not have.
    Missing,
    /// Every parent that is under a root is under this one.
    To(Under),
    /// They are under different roots.
    Apart,
}

impl Led {
    fn and(self, under: Under) -> Self {
        match self {
            Self::Nowhere | Self::Missing => Self::To(under),
            Self::To(held) if held == under => self,
            Self::To(_) | Self::Apart => Self::Apart,
        }
    }

    /// Whether a row under the private root with these parents is one that
    /// whoever is given the root of a securable row does not get: it is such
    /// a row itself, or its parents are under the root of one.
    fn stays_behind(self, ty: &str) -> bool {
        matches!(self, Self::To(_)) || type_kind(ty) == TypeKind::Shared(SharedAt::Root)
    }
}

/// Why the rows that [`Places::not_copied`] counts stay with this server, for
/// a person.
pub const NOT_COPIED: &str = "These rows are securable rows, or name a parent under the root of \
                              one, and they are under the root of this server all the same. A \
                              build from before servers shared rows wrote them, or they were \
                              written before their parent or without it. A row keeps the root of \
                              its first write. So a server that is given access to the securable \
                              row does not get them, nor the rows below them";

/// The rows of shared types that writes in the queue change.
#[derive(Default)]
pub struct Places {
    waiting: HashMap<RowKey, Waits>,
    /// The place of each of those writes, with its row.
    order: VecDeque<(u64, RowKey)>,
    /// The roots that were new and are founded.
    founded: HashMap<u64, ThingId>,
    /// The type of the row that each root which is still new is for.
    news: HashMap<u64, Arc<str>>,
    next: u64,
    /// The rows under the private root whose parents are under one root now,
    /// by their type, as the writes and the start found them.
    behind: BTreeMap<Arc<str>, HashSet<Arc<str>>>,
}

/// Where the events of one batch go. Nothing is noted of it yet.
pub struct Placement {
    /// The root of each event, in their order.
    pub under: Vec<Under>,
    rows: HashMap<RowKey, Waits>,
    /// Each row of the batch under the private root, and whether its parents
    /// are under one root now.
    behind: Vec<(RowKey, bool)>,
    /// Each root that the batch needs founded, with the type of its row.
    news: Vec<(u64, Arc<str>)>,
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
    behind: Vec<(RowKey, bool)>,
    news: Vec<(u64, Arc<str>)>,
    next: u64,
}

impl Places {
    /// Notes that a root that was new has its entry.
    pub fn founded(&mut self, new: u64, thing: ThingId) {
        self.founded.insert(new, thing);
        self.news.remove(&new);
    }

    /// The type of the row that a root which is still new is for. A row
    /// below it can be written first.
    pub fn new_type(&self, new: u64) -> Option<Arc<str>> {
        self.news.get(&new).cloned()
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

    /// Adds the rows under `under` with a write in the queue that leaves the
    /// row with no parent under that root, or with one under another root,
    /// by type. [`Counts::astray`] says it of the writes that have an entry.
    pub fn astray(&self, under: Under, found: &mut BTreeMap<Arc<str>, HashSet<Arc<str>>>) {
        for ((ty, id), waits) in &self.waiting {
            if waits.is_astray && self.known(waits.under) == under {
                found
                    .entry(Arc::clone(ty))
                    .or_default()
                    .insert(Arc::clone(id));
            }
        }
    }

    /// Notes rows under the private root whose parent came after them, and
    /// is under the root of a securable row. They stay where they are.
    pub fn came_late(&mut self, rows: impl IntoIterator<Item = RowKey>) {
        for row in rows {
            self.stays_behind(row, true);
        }
    }

    /// Notes a stored row under the private root whose parents are under
    /// one root. The start asks it of every row that it loads.
    pub fn loaded(&mut self, counts: &Counts, row: RowKey, value: &Value) {
        if counts.home(&row).map(Under::from) != Some(Under::Private) {
            return;
        }
        let home = |parent: &RowKey| counts.home(parent).map(Under::from);
        let is_behind = led(&row.0, value, home).stays_behind(&row.0);
        self.stays_behind(row, is_behind);
    }

    /// How many rows are under the private root though they are securable
    /// rows or their parents are under the root of one, by type.
    pub fn not_copied(&self) -> BTreeMap<String, u64> {
        let counted = self.behind.iter().map(|(ty, rows)| {
            let rows = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            (ty.to_string(), rows)
        });
        counted.collect()
    }

    fn stays_behind(&mut self, (ty, id): RowKey, is_behind: bool) {
        if !is_behind {
            if let Some(rows) = self.behind.get_mut(&ty) {
                rows.remove(&id);
                if rows.is_empty() {
                    self.behind.remove(&ty);
                }
            }
            return;
        }
        let rows = self.behind.entry(Arc::clone(&ty)).or_default();
        if rows.is_empty() {
            tracing::warn!(
                r#type = %ty,
                first = %id,
                "rows of this type stay with this server. {NOT_COPIED}. The health of the \
                 network counts them by type, and this is logged once for each type"
            );
        }
        rows.insert(id);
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

    /// The root that each of `events` goes under. All of them have one, or
    /// this is an error.
    ///
    /// A batch can name a parent after its child, so a row waits for a parent
    /// that the batch writes. What still waits when nothing more is placed
    /// goes as a row whose parent the store does not have.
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
            behind: Vec::new(),
            news: Vec::new(),
            next: self.next,
        };
        for (at, event) in events.iter().enumerate() {
            if let Some(row) = shared_row(event) {
                looks.of_row.entry(row).or_default().push(at);
            }
        }
        let under = looks.place()?;
        Ok(Placement {
            under,
            rows: looks.rows,
            behind: looks.behind,
            news: looks.news,
            next: looks.next,
        })
    }

    /// Notes what [`Self::look`] found, for a batch that is queued at `place`.
    pub fn take(&mut self, placement: Placement, place: u64) {
        let Placement {
            rows,
            behind,
            news,
            next,
            ..
        } = placement;
        self.next = next;
        self.news.extend(news);
        for (row, mut waits) in rows {
            waits.last = place;
            waits.is_astray |= self
                .waiting
                .get(&row)
                .is_some_and(|before| before.is_astray);
            self.order.push_back((place, row.clone()));
            self.waiting.insert(row, waits);
        }
        for (row, is_behind) in behind {
            self.stays_behind(row, is_behind);
        }
    }
}

impl Looks<'_> {
    fn place(&mut self) -> Result<Vec<Under>, (usize, String)> {
        let events = self.events;
        let mut placed: Vec<Option<Under>> = vec![None; events.len()];
        let mut refused: BTreeMap<usize, String> = BTreeMap::new();
        // Whether a row waits for a parent that the batch writes.
        let mut patient = true;
        loop {
            let mut moved = false;
            refused.clear();
            for (at, (event, place)) in events.iter().zip(placed.iter_mut()).enumerate() {
                if place.is_some() {
                    continue;
                }
                match self.one(event, patient) {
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
            if !moved && std::mem::take(&mut patient) {
                // Rows that name each other, or a parent that has no place
                // itself. They go as rows whose parent the store lacks.
                continue;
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

    /// Whether the batch writes the row.
    fn comes(&self, row: &RowKey) -> bool {
        let mut in_batch = self.of_row.get(row).into_iter().flatten();
        in_batch.any(|index| {
            let event = self.events.get(*index);
            event.is_some_and(|event| event.change_type == MEventType::SET)
        })
    }

    /// Where the parents are that the row of `event` names. With `patient`,
    /// a parent that the batch writes and that has no root yet is waited for.
    ///
    /// Says also whether one of them is under a root that another principal
    /// owns.
    fn led(&self, ty: &str, event: &MEvent, patient: bool) -> Result<(Led, bool), String> {
        let mut awaited = None;
        let mut is_foreign = false;
        let led = led(ty, &event.item, |parent| {
            let home = self.home(parent);
            if home.is_none() && patient && self.comes(parent) {
                awaited = Some(parent.clone());
            }
            is_foreign |= matches!(home, Some(Under::Thing(thing)) if !self.counts.is_ours(&thing));
            home
        });
        match awaited {
            Some((parent, id)) => Err(format!("waits for {parent} {id} of the same batch")),
            None => Ok((led, is_foreign)),
        }
    }

    /// Refuses a write after which a node of another principal would go on
    /// reading a row that its parents no longer put under the root, and one
    /// that puts a row of this store's owner below a row of another one.
    /// `is_foreign` says that a parent is under a root of another principal.
    fn or_read_on(
        &self,
        (ty, id): &RowKey,
        held: Under,
        (led, is_foreign): (Led, bool),
    ) -> Result<(), String> {
        let Under::Thing(thing) = held else {
            return Ok(());
        };
        // A row of a root type is the root itself.
        if led == Led::To(held) || type_kind(ty) == TypeKind::Shared(SharedAt::Root) {
            return Ok(());
        }
        let is_ours = self.counts.is_ours(&thing);
        if is_ours && is_foreign {
            // No node counts a change that names a parent under a root of
            // another owner than the owner of its own root.
            return Err(format!(
                "{ty} {id} is under the root of a securable row of this server, and it names a \
                 row under a root that another principal owns. A row keeps the root of its \
                 first write, so it cannot go below that row. Write a row with a new id there, \
                 and remove this one. The id of this row stays under its root, also when the \
                 row is removed"
            ));
        }
        if is_ours && !self.counts.is_lent(&thing) {
            return Ok(());
        }
        let now = match led {
            // A node that holds a part of a root can lack the parent.
            Led::Missing if !is_ours => return Ok(()),
            Led::Missing => "names a row that this server does not have",
            Led::Nowhere => "names no row under that root any more",
            Led::To(_) | Led::Apart => "names a row under another root now",
        };
        Err(format!(
            "{ty} {id} was first written under the root of a securable row that servers of more \
             than one principal hold, and it {now}. A row keeps the root of its first write, so \
             those servers would go on reading it there. Write a row with a new id in the new \
             place, and remove this one. The id of this row stays under its root, also when the \
             row is removed"
        ))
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

    /// Notes where the row of `event` goes. `is_behind` says of a row under
    /// the private root that its parents are under one root now, and
    /// `is_astray` of a row under another root that its parents are not
    /// under that root.
    fn note(
        &mut self,
        row: RowKey,
        under: Under,
        event: &MEvent,
        (is_behind, is_astray): (bool, bool),
    ) {
        let removed = event.change_type == MEventType::DEL;
        if under == Under::Private {
            self.behind.push((row.clone(), is_behind && !removed));
        }
        let before = self
            .rows
            .get(&row)
            .or_else(|| self.places.waiting.get(&row));
        let is_astray = is_astray || before.is_some_and(|before| before.is_astray);
        let waits = Waits {
            under,
            last: 0,
            is_astray,
        };
        self.rows.insert(row, waits);
    }

    /// The root for one event. With `patient`, its row waits for a parent
    /// that the batch writes and that has no root yet.
    fn one(&mut self, event: &MEvent, patient: bool) -> Result<Under, String> {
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
            self.note(row, held, event, (false, false));
            return Ok(held);
        }
        let (led, is_foreign) = self.led(ty, event, patient)?;
        if let Some(held) = held {
            // A row keeps the root of its first write.
            self.or_read_on(&row, held, (led, is_foreign))?;
            let is_behind = led.stays_behind(ty);
            // A row of a root type is the root itself.
            let is_astray =
                held != Under::Private && kind == SharedAt::Below && led != Led::To(held);
            self.note(row, held, event, (is_behind, is_astray));
            return Ok(held);
        }
        let under = match (led, kind) {
            (Led::To(under), _) => under,
            (Led::Nowhere | Led::Missing | Led::Apart, SharedAt::Root) => {
                let new = Under::New(self.next);
                self.news.push((self.next, Arc::clone(ty)));
                self.next = self.next.saturating_add(1);
                new
            }
            (Led::Nowhere | Led::Missing | Led::Apart, SharedAt::Below) => Under::Private,
        };
        if self.is_closed(under, ty) {
            return Err(format!(
                "{ty} {id} would be under the root of the row that it names, which another \
                 principal owns, and this store does not write under it. A grant to write {ty} \
                 there would let it"
            ));
        }
        self.or_unopened(under, ty, id)?;
        self.note(row, under, event, (false, false));
        Ok(under)
    }
}

/// Where the parents are that a row of the type `ty` names, read from the
/// row with the fields that the securable tree has for the type. `home`
/// gives the root of a row, and `None` for one that has none.
fn led(ty: &str, row: &Value, mut home: impl FnMut(&RowKey) -> Option<Under>) -> Led {
    let ways = ways(ty);
    if ways.is_empty() {
        return Led::Nowhere;
    }
    let read = lookup_item_registration(ty).and_then(|item| (item.parse)(row.clone()).ok());
    let Some(read) = read else {
        return Led::Nowhere;
    };
    let read: &dyn AnyItem = &*read;
    let mut led = Led::Nowhere;
    for way in ways {
        let Some(id) = (way.fk)(read.as_any()) else {
            continue;
        };
        led = match (home(&(way.parent.into(), id)), led) {
            (None, Led::Nowhere) => Led::Missing,
            // A parent under the private root decides nothing, and neither
            // does one that is not there beside one that is.
            (Some(Under::Private) | None, led) => led,
            (Some(under), led) => led.and(under),
        };
    }
    led
}

/// The row of an event, when its type is shared and it has an id.
fn shared_row(event: &MEvent) -> Option<RowKey> {
    let is_shared = matches!(type_kind(&event.item_type), TypeKind::Shared(_));
    let id = event.item.get("id").and_then(Value::as_str)?;
    is_shared.then(|| (Arc::clone(&event.item_type), id.into()))
}
