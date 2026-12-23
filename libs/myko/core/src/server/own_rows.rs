//! Settles which row an item ends on when this host and others write one log.
//!
//! A host applies its own write at once and learns the row's place in the log
//! only when it reads the row back. Every host ends on the log's last row for
//! an item by one rule: **a row read from the log counts only if its id is
//! above the highest id read for the item.** The order rows are read in does
//! not matter.
//!
//! - Another host's row that counts is applied at once.
//! - This host's row that counts is compared with the store, and stored if
//!   the store holds something else. While a write of the item runs or a row
//!   it sent is unread, the row is kept, and compared once neither is so.
//! - The comparison is by identity first: a write remembers what it put in
//!   the store, so its row finds the store holding that without a look at
//!   the content. A row is never stored over a live-only value, nor over what
//!   a later write of this host put there whose row is still unread, and only
//!   if no write of the item began since the comparison.
//! - A host that has seen no other host's row, read or in a snapshot, applies
//!   nothing. What it would apply it keeps, until it sees one.
//! - A host that never applies its own rows of a type again, as a partitioned
//!   server, has their ids counted, and keeps another host's row while a
//!   write of its own is ahead of the log, so that an older row cannot
//!   replace a newer one of its own.
//! - A snapshot's row counts as one read. While a write of this host is
//!   ahead of the log, or the host holds its own copy of the item, the row is
//!   kept and not loaded. The snapshot says which of the rows this host
//!   still awaits it holds, so that a write is ahead of the log only if its
//!   row is above the snapshot.
//! - A live-only write and the reader's storing of a row for the same item
//!   exclude each other, so the reader knows of every live-only value.
//!
//! An entry lives while a write of its item runs or its row is unread, while
//! a row is kept for it, and while the reader may still hand in a lower id
//! than the highest read. With no reader, only running writes have one.

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::log_tail::LogId;
use crate::{
    core::item::AnyItem,
    wire::{MEvent, MEventType, intern_entity_type},
};

/// An item's type and id.
pub(super) type Key = (Arc<str>, Arc<str>);

fn key_of(event: &MEvent) -> Option<Key> {
    let id = event.item.get("id")?.as_str()?;
    Some((event.item_type.clone(), Arc::from(id)))
}

/// What a write put in the store. It tells whether the store still holds
/// that, whatever the content: a row read back from a log need not equal the
/// item it was written from.
#[derive(Clone)]
pub(super) struct Stored(Weak<dyn AnyItem>);

impl Stored {
    pub(super) fn of(item: &Arc<dyn AnyItem>) -> Self {
        Self(Arc::downgrade(item))
    }

    /// Whether `held` is what the write stored. The address is not reused
    /// while this lives.
    pub(super) fn is(&self, held: &Arc<dyn AnyItem>) -> bool {
        std::ptr::addr_eq(self.0.as_ptr(), Arc::as_ptr(held))
    }

}

/// Tells this host's rows for one item apart before the log numbers them. An
/// event this process makes has a time no other of its events has.
#[derive(Clone, PartialEq, Eq)]
struct RowId {
    tx: Arc<str>,
    created_at: Arc<str>,
    change: MEventType,
}

impl RowId {
    fn of(event: &MEvent) -> Self {
        Self {
            tx: event.tx.clone(),
            created_at: event.created_at.clone(),
            change: event.change_type,
        }
    }
}

#[derive(Default)]
struct Item {
    /// The highest id read for the item.
    at: Option<LogId>,
    /// Writes of this host now running.
    writing: usize,
    /// Rows the reader is now putting in the store.
    applying: usize,
    /// A write of this host began since a row of the item was last handed
    /// out to store, so the store may not hold that row.
    dirty: bool,
    /// The row `at`, held back from the store.
    kept: Option<Kept>,
    /// The rows this host sent and has not read back, oldest first.
    wrote: VecDeque<Sent>,
    /// The last row of this host that a snapshot being loaded said it holds,
    /// and what its write stored.
    in_snapshot: Option<(RowId, Stored)>,
    /// What the last live-only write stored, or `Live::Deleted`.
    live: Option<Live>,
}

/// A row this host sent and has not read back.
struct Sent {
    row: RowId,
    /// What its write stored, or `None` for a delete.
    stored: Option<Stored>,
    /// A row sent after this one was read back. One producer numbers a
    /// host's rows in the order it gets them, so this row is most likely
    /// lost, and the item no longer waits for it. What its write stored is
    /// still not replaced by an earlier row: two writes can reach the
    /// producer in another order than they say what they send.
    passed: bool,
}

impl Sent {
    /// Nothing can show that the store still holds what the write left.
    fn spent(&self, holds: bool) -> bool {
        self.passed
            && match &self.stored {
                Some(stored) => stored.0.strong_count() == 0,
                None => holds,
            }
    }
}

/// What a live-only write left in the store.
enum Live {
    Set(Stored),
    Deleted,
}

/// A kept row and what its write stored, if this host wrote it and knows.
enum Kept {
    /// To compare with the store once the item is quiet.
    Unchecked(MEvent, Option<Stored>),
    /// The store held something else while this host applied nothing.
    Unapplied(MEvent, Option<Stored>),
    /// The store held what a later write of this host stored, whose row is
    /// unread. To compare again once one of those rows is read or given up.
    Behind(MEvent, Option<Stored>),
}

impl Item {
    /// No write of this host is in the store ahead of the log.
    fn quiet(&self) -> bool {
        self.writing == 0 && self.wrote.iter().all(|sent| sent.passed)
    }

    /// The kept row can go to the reader. `shared` tells that the reader
    /// applies what the store does not hold.
    fn due(&self, shared: bool) -> bool {
        self.quiet()
            && self.applying == 0
            && match self.kept {
                Some(Kept::Unchecked(..)) => true,
                Some(Kept::Unapplied(..)) => shared,
                Some(Kept::Behind(..)) | None => false,
            }
    }

    /// Nothing is left to do for the item but to remember `at`.
    fn spent(&self) -> bool {
        self.quiet() && self.applying == 0 && self.kept.is_none() && self.wrote.is_empty()
    }

    /// The reader has `row` of this host. Returns what its write stored.
    fn read_back(&mut self, row: &RowId) -> Option<Stored> {
        let place = self.wrote.iter().position(|sent| sent.row == *row)?;
        for earlier in self.wrote.iter_mut().take(place) {
            earlier.passed = true;
        }
        self.compare_again();
        self.wrote.remove(place).and_then(|sent| sent.stored)
    }

    /// The write that sent `row` ended without the log taking its row, as far
    /// as this host knows.
    fn gave_up(&mut self, row: &RowId) {
        if let Some(place) = self.wrote.iter().position(|sent| sent.row == *row) {
            self.wrote.remove(place);
        }
        self.compare_again();
    }

    fn note_live(&mut self, live: Live) {
        self.dirty = true;
        self.live = Some(live);
        self.compare_again();
    }

    /// What the store holds for the item may no longer be ahead of the log.
    fn compare_again(&mut self) {
        if let Some(Kept::Behind(row, stored)) =
            self.kept.take_if(|kept| matches!(kept, Kept::Behind(..)))
        {
            self.kept = Some(Kept::Unchecked(row, stored));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Writer {
    /// This host, which stores its row of the type again where the store
    /// holds something else.
    ThisHost,
    /// This host, which leaves its rows of the type as it wrote them.
    ThisHostAsWritten,
    AnotherHost,
    /// Another host, on a host that leaves its rows of the type as it wrote
    /// them: the row waits while a write of this host is ahead of the log.
    AnotherHostAfterOwn,
}

impl Writer {
    const fn is_this_host(self) -> bool {
        matches!(self, Self::ThisHost | Self::ThisHostAsWritten)
    }
}

/// A row to put in the store.
pub(super) struct Due<'a> {
    pub event: Cow<'a, MEvent>,
    /// The item and the row's id, or `None` when the row names no item.
    key: Option<(Key, LogId)>,
    /// The store may hold the row already, or something the row must not
    /// replace. Otherwise the row is another host's, to apply as it is read.
    pub check: bool,
    /// What the row's write stored, if this host wrote it and knows.
    pub stored: Option<Stored>,
}

/// What the reader found for a row it was to put in the store.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The store holds the row, or the reader put it there or tried to, or
    /// the store holds a live-only value that no row of this host replaces.
    Settled,
    /// The store holds something else, and this host applies nothing.
    Differs,
    /// The store holds what a later write of this host stored, whose row is
    /// unread.
    Behind,
}

/// What the store holds for an item, as against the log.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ahead {
    /// A live-only value.
    Live,
    /// What a write of this host stored whose row is unread.
    Unread,
    No,
}

/// Holds off the writes of every item while the reader stores a row. Writes
/// that began before it was taken have been seen.
pub(super) struct Settling<'a>(
    #[allow(dead_code)] MutexGuard<'a, State>,
    #[allow(dead_code)] MutexGuard<'a, ()>,
);

/// One live-only write, which no row follows, from before its store change.
/// Call [`LiveWrite::stored`] once the store has changed, then drop it.
pub(super) struct LiveWrite<'a> {
    rows: &'a OwnRows,
    _gates: Vec<MutexGuard<'a, ()>>,
}

impl LiveWrite<'_> {
    /// The store holds `items`, or holds none of them after a delete.
    pub(super) fn stored(&self, items: &[Arc<dyn AnyItem>], change: MEventType) {
        let mut state = self.rows.state();
        // A row is compared with the store only for an item with an entry.
        if state.items.is_empty() {
            return;
        }
        for item in items {
            let key = (intern_entity_type(item.entity_type()), item.id());
            if let Some(entry) = state.items.get_mut(&key) {
                entry.note_live(match change {
                    MEventType::SET => Live::Set(Stored::of(item)),
                    MEventType::DEL => Live::Deleted,
                });
            }
        }
    }
}

/// A live-only write and the reader's storing of a row exclude each other
/// for one item, so that the reader knows of every live-only value in the
/// store. One lock for all items would put every live-only write in a line.
struct Gates([Mutex<()>; 64]);

impl Default for Gates {
    fn default() -> Self {
        Self(std::array::from_fn(|_| Mutex::default()))
    }
}

impl Gates {
    fn of(&self, id: &str) -> usize {
        let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        usize::try_from(hash % (self.0.len() as u64)).unwrap_or_default()
    }

    fn hold(&self, gate: usize) -> MutexGuard<'_, ()> {
        self.0[gate].lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a snapshot's load does with a row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Loaded {
    /// Put it in the store, as a snapshot is loaded.
    Store,
    /// Leave the store as it is.
    Leave,
}

impl Due<'_> {
    fn names(&self, key: &Key) -> bool {
        self.key.as_ref().is_some_and(|(named, _)| named == key)
    }
}

/// Rows of one change to put in the store together. Hand them back to
/// [`OwnRows::stored`].
pub(super) struct Batch<'a> {
    pub rows: Vec<Due<'a>>,
    /// Another host writes this log. Otherwise nothing is applied, and the
    /// rows are only compared with the store.
    pub shared: bool,
}

#[derive(Default)]
pub(super) struct State {
    items: HashMap<Key, Item>,
    /// Items whose kept row may be ready to apply.
    due: Vec<Key>,
    /// Items remembered only for `at`, lowest first.
    passed: BTreeSet<(LogId, Key)>,
    /// The lowest id the reader may still hand in below one it has read.
    floor: Option<LogId>,
    shared: bool,
    /// Rows numbered here because their reader has no ids.
    numbered: u64,
}

impl State {
    /// Another host writes this log, so what was kept can be applied.
    fn share(&mut self) {
        if !std::mem::replace(&mut self.shared, true) {
            let Self { items, due, .. } = self;
            due.extend(
                items
                    .iter()
                    .filter(|(_, item)| item.due(true))
                    .map(|(key, _)| key.clone()),
            );
        }
    }

    /// Queue an item's kept row, or drop an item nothing is left to do for.
    fn settle(&mut self, key: &Key) {
        let Some(item) = self.items.get(key) else {
            return;
        };
        if item.due(self.shared) {
            self.due.push(key.clone());
        } else if item.spent() {
            match (item.at, self.floor) {
                (Some(at), Some(floor)) if at > floor => {
                    self.passed.insert((at, key.clone()));
                }
                _ => {
                    self.items.remove(key);
                }
            }
        }
    }

    /// Forget the ids no lower one can follow.
    fn pass(&mut self, floor: Option<LogId>) {
        self.floor = floor;
        while let Some((id, _)) = self.passed.first()
            && floor.is_none_or(|floor| *id < floor)
            && let Some((id, key)) = self.passed.pop_first()
        {
            if self
                .items
                .get(&key)
                .is_some_and(|item| item.at == Some(id) && item.spent())
            {
                self.items.remove(&key);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct OwnRows {
    state: Mutex<State>,
    /// Readers now following the log. Without one, only the writes now
    /// running are tracked.
    readers: AtomicUsize,
    /// A reader without ids follows, which never says that it stops.
    unnumbered: AtomicBool,
    gates: Gates,
}

impl OwnRows {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A reader starts following the log.
    pub(super) fn follow(&self) {
        self.readers.fetch_add(1, Ordering::SeqCst);
    }

    /// A reader that has no ids reads. It follows from now on.
    pub(super) fn follow_for_good(&self) {
        if !self.unnumbered.swap(true, Ordering::SeqCst) {
            self.follow();
        }
    }

    fn followed(&self) -> bool {
        self.readers.load(Ordering::SeqCst) > 0
    }

    /// A reader is gone. With the last one, only the writes now running are
    /// left to track: the next reader may start before they end.
    pub(super) fn unfollow(&self) {
        if self.readers.fetch_sub(1, Ordering::SeqCst) == 1 {
            let mut state = self.state();
            let mut items = std::mem::take(&mut state.items);
            items.retain(|_, item| item.writing > 0);
            for item in items.values_mut() {
                *item = Item {
                    writing: item.writing,
                    dirty: true,
                    ..Item::default()
                };
            }
            *state = State {
                items,
                ..State::default()
            };
        }
    }

    /// Start a write whose row a reader will read back. Call it before the
    /// store changes and before the row is written.
    ///
    /// `stored` is what the write puts in the store, or `None` for a delete.
    pub(super) fn write(
        self: &Arc<Self>,
        entity_type: &str,
        id: Arc<str>,
        stored: Option<Stored>,
    ) -> OwnWrite {
        let key = (Arc::from(entity_type), id);
        let mut state = self.state();
        let item = state.items.entry(key.clone()).or_default();
        item.dirty = true;
        item.writing = item.writing.saturating_add(1);
        drop(state);
        OwnWrite {
            rows: self.clone(),
            key,
            stored,
            sent: None,
            done: false,
        }
    }

    /// Start a live-only write of `items`, which no row will follow. Call it
    /// before the store changes. Lock order: these gates, then the state.
    pub(super) fn live(&self, items: &[Arc<dyn AnyItem>]) -> Option<LiveWrite<'_>> {
        if !self.followed() {
            return None;
        }
        // In one order, so that two writes of several items cannot wait on
        // each other.
        let mut gates: Vec<_> = items.iter().map(|item| self.gates.of(&item.id())).collect();
        gates.sort_unstable();
        gates.dedup();
        Some(LiveWrite {
            rows: self,
            _gates: gates.into_iter().map(|gate| self.gates.hold(gate)).collect(),
        })
    }

    /// Whether `held`, which the store holds for the item of `due`, is ahead
    /// of the log, so that no row of this host replaces it yet.
    pub(super) fn ahead(&self, due: &Due<'_>, held: Option<&Arc<dyn AnyItem>>) -> Ahead {
        let mut state = self.state();
        let Some(item) = due
            .key
            .as_ref()
            .and_then(|(key, _)| state.items.get_mut(key))
        else {
            return Ahead::No;
        };
        item.wrote.retain(|sent| !sent.spent(held.is_some()));
        match (held, &item.live) {
            (Some(held), Some(Live::Set(live))) if live.is(held) => return Ahead::Live,
            (None, Some(Live::Deleted)) => return Ahead::Live,
            _ => {}
        }
        match held {
            Some(held)
                if item
                    .wrote
                    .iter()
                    .any(|sent| sent.stored.as_ref().is_some_and(|stored| stored.is(held))) =>
            {
                Ahead::Unread
            }
            None if item.wrote.iter().any(|sent| sent.stored.is_none()) => Ahead::Unread,
            _ => Ahead::No,
        }
    }

    /// The reader is about to store a row it was handed for the item. Returns
    /// `None` when a write of the item began since, which the row must not
    /// replace: the row is then compared again. Hold what it returns across
    /// the store's change, and across nothing that writes.
    pub(super) fn settling(&self, entity_type: &str, id: &Arc<str>) -> Option<Settling<'_>> {
        let gate = self.gates.hold(self.gates.of(id));
        let state = self.state();
        let item = state.items.get(&(Arc::from(entity_type), id.clone()))?;
        (item.quiet() && !item.dirty && item.applying > 0).then_some(Settling(state, gate))
    }

    /// Number `count` rows of a reader that has no ids, in the order read.
    pub(super) fn number(&self, count: usize) -> u64 {
        let mut state = self.state();
        let first = state.numbered.saturating_add(1);
        state.numbered = state
            .numbered
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        first
    }

    /// The reader may still hand in ids from `oldest_unread` on that are below
    /// one it has read. Call it before a read and, with [`pass`](Self::pass),
    /// after.
    pub(super) fn expect(&self, oldest_unread: Option<LogId>) {
        let mut state = self.state();
        state.floor = match (state.floor, oldest_unread) {
            (Some(floor), Some(oldest)) => Some(floor.min(oldest)),
            (floor, oldest) => floor.or(oldest),
        };
    }

    pub(super) fn pass(&self, oldest_unread: Option<LogId>) {
        self.state().pass(oldest_unread);
    }

    /// Take one change a reader read, its rows in log order.
    pub(super) fn read<'a>(
        &self,
        change: impl Iterator<Item = (LogId, &'a MEvent, Writer)>,
    ) -> Batch<'a> {
        let mut state = self.state();
        let mut rows = Vec::new();
        for (id, event, writer) in change {
            if !writer.is_this_host() {
                state.share();
            }
            let Some(key) = key_of(event) else {
                if !writer.is_this_host() {
                    rows.push(Due {
                        event: Cow::Borrowed(event),
                        key: None,
                        check: false,
                        stored: None,
                    });
                }
                continue;
            };
            let item = state.items.entry(key.clone()).or_default();
            let stored = writer
                .is_this_host()
                .then(|| item.read_back(&RowId::of(event)))
                .flatten();
            if item.at.is_some_and(|at| id <= at) {
                state.settle(&key);
                continue;
            }
            item.at = Some(id);
            // A log can hold a row twice. The second copy is the same write.
            let stored = stored.or_else(|| match item.kept.take() {
                Some(Kept::Unchecked(kept, stored) | Kept::Unapplied(kept, stored) | Kept::Behind(kept, stored))
                    if writer.is_this_host() && RowId::of(&kept) == RowId::of(event) =>
                {
                    stored
                }
                _ => None,
            });
            item.kept = None;
            // A change's last row for an item is the item's state.
            if let Some(earlier) = rows.iter().position(|due| due.names(&key)) {
                rows.remove(earlier);
                item.applying = item.applying.saturating_sub(1);
            }
            let check = match writer {
                Writer::AnotherHost => {
                    item.dirty = !item.quiet();
                    false
                }
                Writer::ThisHostAsWritten => {
                    state.settle(&key);
                    continue;
                }
                // A write of this host is in the store ahead of the log, or
                // may yet get there. Its row need not follow this one.
                Writer::ThisHost | Writer::AnotherHostAfterOwn if !item.quiet() => {
                    item.kept = Some(Kept::Unchecked(event.clone(), stored));
                    continue;
                }
                Writer::AnotherHostAfterOwn => {
                    item.dirty = false;
                    false
                }
                Writer::ThisHost => {
                    item.dirty = false;
                    true
                }
            };
            item.applying = item.applying.saturating_add(1);
            rows.push(Due {
                event: Cow::Borrowed(event),
                key: Some((key, id)),
                check,
                stored,
            });
        }
        Batch {
            rows,
            shared: state.shared,
        }
    }

    /// The kept rows that can go to the store now, to store together.
    pub(super) fn take_kept(&self) -> Option<Batch<'static>> {
        let mut state = self.state();
        let shared = state.shared;
        let mut rows = Vec::new();
        for key in std::mem::take(&mut state.due) {
            let Some(item) = state.items.get_mut(&key).filter(|item| item.due(shared)) else {
                continue;
            };
            let (
                Some(Kept::Unchecked(kept, stored) | Kept::Unapplied(kept, stored)),
                Some(at),
            ) = (item.kept.take(), item.at)
            else {
                continue;
            };
            item.dirty = false;
            item.applying = item.applying.saturating_add(1);
            rows.push(Due {
                event: Cow::Owned(kept),
                key: Some((key, at)),
                check: true,
                stored,
            });
        }
        drop(state);
        (!rows.is_empty()).then_some(Batch { rows, shared })
    }

    /// The reader is done with `rows`, each with what it found.
    pub(super) fn stored<'a>(&self, rows: impl Iterator<Item = (Due<'a>, Outcome)>) {
        let mut state = self.state();
        for (due, outcome) in rows {
            let Some((key, id)) = due.key else { continue };
            if let Some(item) = state.items.get_mut(&key) {
                item.applying = item.applying.saturating_sub(1);
                // A row read since has taken this one's place.
                if item.at == Some(id) {
                    let (row, stored) = (due.event.into_owned(), due.stored);
                    item.kept = match outcome {
                        // A write began meanwhile.
                        _ if item.dirty => Some(Kept::Unchecked(row, stored)),
                        Outcome::Settled => None,
                        Outcome::Differs => Some(Kept::Unapplied(row, stored)),
                        Outcome::Behind => Some(Kept::Behind(row, stored)),
                    };
                }
            }
            state.settle(&key);
        }
    }

    /// A snapshot of the log is about to be stored, and the reader resumes
    /// above it. Returns the items this host has a write ahead of the log
    /// for, and the transaction ids of the rows it sent for them. Such a row
    /// is either in the snapshot, which then says so through
    /// [`in_snapshot`](Self::in_snapshot), or the reader reads it later.
    pub(super) fn loading(&self, oldest_unread: Option<LogId>) -> (Vec<Key>, Vec<Arc<str>>) {
        let mut state = self.state();
        state.floor = oldest_unread;
        let keys: Vec<_> = state.items.keys().cloned().collect();
        let (mut written, mut sent) = (Vec::new(), Vec::new());
        for key in keys {
            let ahead = state
                .items
                .get(&key)
                .filter(|item| !item.quiet());
            if let Some(item) = ahead {
                for row in item.wrote.iter().map(|sent| &sent.row) {
                    if !sent.contains(&row.tx) {
                        sent.push(row.tx.clone());
                    }
                }
                written.push(key);
            } else {
                state.settle(&key);
            }
        }
        (written, sent)
    }

    /// A row of this host is at or below the snapshot, so the reader will not
    /// hand it in.
    pub(super) fn in_snapshot(&self, event: &MEvent) {
        let Some(key) = key_of(event) else { return };
        let mut state = self.state();
        if let Some(item) = state.items.get_mut(&key) {
            let row = RowId::of(event);
            item.in_snapshot = item.read_back(&row).map(|stored| (row, stored));
            // The entry stays until `loaded_all`: `loaded` may yet name
            // the item.
        }
    }

    /// The snapshot's rows are all in.
    pub(super) fn loaded_all(&self) {
        let mut state = self.state();
        let keys: Vec<_> = state.items.keys().cloned().collect();
        for key in keys {
            if let Some(item) = state.items.get_mut(&key) {
                item.in_snapshot = None;
            }
            state.settle(&key);
        }
    }

    /// The snapshot holds the row `id` as the latest of its item. `holds`
    /// tells that the store holds the item.
    pub(super) fn loaded(&self, event: &MEvent, id: LogId, writer: Writer, holds: bool) -> Loaded {
        let mut state = self.state();
        if !writer.is_this_host() {
            state.share();
        }
        // This host's copy may be of another row of its own.
        let own_copy = writer == Writer::ThisHost && holds;
        let unless_own_copy = if own_copy { Loaded::Leave } else { Loaded::Store };
        let Some(key) = key_of(event) else {
            return Loaded::Store;
        };
        if !own_copy
            && state.floor.is_none_or(|floor| id < floor)
            && !state.items.contains_key(&key)
        {
            return Loaded::Store;
        }
        let item = state.items.entry(key.clone()).or_default();
        let stored = writer.is_this_host().then(|| RowId::of(event)).and_then(|row| {
            let named = item.in_snapshot.take_if(|(named, _)| *named == row);
            item.read_back(&row).or(named.map(|(_, stored)| stored))
        });
        if item.at >= Some(id) {
            state.settle(&key);
            return unless_own_copy;
        }
        item.at = Some(id);
        // A write of this host that is ahead of the log has its row above
        // the snapshot, so this row is not the item's last.
        let loaded = if writer == Writer::ThisHostAsWritten {
            item.kept = None;
            if item.quiet() {
                Loaded::Store
            } else {
                Loaded::Leave
            }
        } else if own_copy || !item.quiet() {
            item.kept = Some(Kept::Unchecked(event.clone(), stored));
            Loaded::Leave
        } else {
            item.kept = None;
            Loaded::Store
        };
        state.settle(&key);
        loaded
    }
}

/// One write of this host, from before its store change until its row is both
/// written and applied. Dropped before that, its row is not awaited.
pub(super) struct OwnWrite {
    rows: Arc<OwnRows>,
    key: Key,
    stored: Option<Stored>,
    sent: Option<RowId>,
    done: bool,
}

impl OwnWrite {
    /// Await `event`, the write's row as the log gets it. Call it before the
    /// log does, or a reader could read the row first.
    pub(super) fn sending(&mut self, event: &MEvent) {
        if !self.rows.followed() {
            return;
        }
        let row = RowId::of(event);
        self.sent = Some(row.clone());
        if let Some(item) = self.rows.state().items.get_mut(&self.key) {
            item.wrote.push_back(Sent {
                row,
                stored: self.stored.clone(),
                passed: false,
            });
        }
    }

    /// The log took the row and the store holds it.
    pub(super) fn done(mut self) {
        self.done = true;
    }
}

impl Drop for OwnWrite {
    fn drop(&mut self) {
        let mut state = self.rows.state();
        let Some(item) = state.items.get_mut(&self.key) else {
            return;
        };
        item.writing = item.writing.saturating_sub(1);
        if !self.rows.followed() {
            // No reader will read the row back.
            if item.writing == 0 {
                state.items.remove(&self.key);
            }
            return;
        }
        if self.done {
            // The store holds what this write put there, so a live-only
            // delete before it is undone.
            if self.stored.is_some() && matches!(item.live, Some(Live::Deleted)) {
                item.live = None;
            }
        } else {
            // The log may not have the row, and the store may hold what the
            // write put there all the same.
            match &self.sent {
                Some(sent) => item.gave_up(sent),
                None => item.compare_again(),
            }
        }
        state.settle(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn row(value: u32) -> MEvent {
        MEvent::set_from_value("Item", json!({ "id": "e", "value": value }), "this-host")
    }

    fn write(rows: &Arc<OwnRows>, value: u32, taken: bool) -> MEvent {
        let event = row(value);
        let mut write = rows.write("Item", "e".into(), None);
        write.sending(&event);
        if taken {
            write.done();
        }
        event
    }

    fn read(rows: &OwnRows, id: u64, event: &MEvent, oldest_unread: Option<u64>) {
        rows.expect(oldest_unread.map(LogId));
        let batch = rows.read(std::iter::once((LogId(id), event, Writer::ThisHost)));
        rows.stored(batch.rows.into_iter().map(|due| (due, Outcome::Settled)));
        compare_kept(rows);
        rows.pass(oldest_unread.map(LogId));
    }

    /// The reader finds every kept row in the store.
    fn compare_kept(rows: &OwnRows) {
        while let Some(batch) = rows.take_kept() {
            rows.stored(batch.rows.into_iter().map(|due| (due, Outcome::Settled)));
        }
    }

    /// A host runs for months, so an item must cost nothing once its rows are
    /// read, whatever happened to its writes.
    #[test]
    fn nothing_is_remembered_of_an_item_whose_rows_were_read() {
        let rows = Arc::<OwnRows>::default();
        rows.follow();
        write(&rows, 0, false);
        assert!(rows.state().items.is_empty(), "after a refused write");
        let earlier = write(&rows, 1, true);
        read(&rows, 1, &earlier, None);
        read(&rows, 2, &write(&rows, 2, true), None);
        assert!(rows.state().items.is_empty(), "after rows read in order");

        read(&rows, 9, &write(&rows, 3, true), Some(5));
        assert_eq!(rows.state().items.len(), 1, "while a lower id may follow");
        read(&rows, 5, &row(4), None);
        assert!(rows.state().items.is_empty(), "once none can");

        let running = rows.write("Item", "e".into(), None);
        read(&rows, 10, &row(5), None);
        assert_eq!(rows.state().items.len(), 1, "while a write runs");
        running.done();
        compare_kept(&rows);
        assert!(
            rows.state().items.is_empty(),
            "once it has ended and the reader has compared the row"
        );

        let in_snapshot = write(&rows, 5, true);
        assert_eq!(rows.loading(None).1.len(), 1, "a row the snapshot may hold");
        rows.in_snapshot(&in_snapshot);
        rows.loaded_all();
        assert!(rows.state().items.is_empty(), "after a snapshot");

        write(&rows, 6, true);
        rows.unfollow();
        assert!(rows.state().items.is_empty(), "with no reader left");
        write(&rows, 7, true);
        assert!(rows.state().items.is_empty(), "after a write no reader saw");
    }
}

#[cfg(test)]
#[path = "own_rows_model.rs"]
mod model;
