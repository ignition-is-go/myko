//! Settles which row an item ends on when this host and others write one log.
//!
//! A host applies its own write at once and learns the row's place in the log
//! only when it reads the row back. Every host ends on the log's last row for
//! an item by one rule: **a row read from the log counts only if its id is
//! above the highest id read for the item.** The order rows are read in does
//! not matter.
//!
//! - Another host's row that counts is applied at once.
//! - This host's row that counts is compared with the store, and applied if
//!   the store holds something else. While a write of the item runs or a row
//!   it sent is unread, the row is kept, and compared once neither is so.
//! - A host that has seen no other host's row, read or in a snapshot, applies
//!   nothing. What it would apply it keeps, until it sees one.
//! - A host that never applies its own rows of a type again, as a partitioned
//!   server, still has their ids counted, so that an older row cannot replace
//!   them.
//! - A snapshot's row counts as one read. When it is this host's and the
//!   load leaves it out because the host holds the item, it is compared with
//!   the store like a row read.
//!
//! An entry lives while a write of its item runs or its row is unread, while
//! a row is kept for it, and while the reader may still hand in a lower id
//! than the highest read. With no reader, only running writes have one.

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::log_tail::LogId;
use crate::wire::MEvent;

/// An item's type and id.
pub(super) type Key = (Arc<str>, Arc<str>);

fn key_of(event: &MEvent) -> Option<Key> {
    let id = event.item.get("id")?.as_str()?;
    Some((event.item_type.clone(), Arc::from(id)))
}

/// Tells this host's rows for one item apart before the log numbers them.
#[derive(Clone, PartialEq, Eq)]
struct RowId {
    tx: Arc<str>,
    created_at: Arc<str>,
}

impl RowId {
    fn of(event: &MEvent) -> Self {
        Self {
            tx: event.tx.clone(),
            created_at: event.created_at.clone(),
        }
    }
}

#[derive(Default)]
struct Item {
    /// The highest id read for the item.
    at: Option<LogId>,
    /// The last row this host sent for the item, until it is read back.
    local: Option<RowId>,
    /// Writes of this host now running.
    writing: usize,
    /// Rows the reader is now putting in the store.
    applying: usize,
    /// A write of this host began since a row of the item was last handed
    /// out to store, so the store may not hold that row.
    dirty: bool,
    /// The row `at`, held back from the store.
    kept: Option<Kept>,
}

enum Kept {
    /// To compare with the store once the item is quiet.
    Unchecked(MEvent),
    /// The store held something else while this host applied nothing.
    Unapplied(MEvent),
}

impl Item {
    /// No write of this host is in the store ahead of the log.
    const fn quiet(&self) -> bool {
        self.writing == 0 && self.local.is_none()
    }

    /// The kept row can go to the reader. `shared` tells that the reader
    /// applies what the store does not hold.
    const fn due(&self, shared: bool) -> bool {
        self.quiet()
            && self.applying == 0
            && match self.kept {
                Some(Kept::Unchecked(_)) => true,
                Some(Kept::Unapplied(_)) => shared,
                None => false,
            }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Writer {
    /// This host, whose writes of the row's type are tracked here.
    ThisHost,
    /// This host, which leaves its rows of the type as it wrote them.
    ThisHostAsWritten,
    AnotherHost,
}

/// A row to put in the store.
pub(super) struct Due<'a> {
    pub event: Cow<'a, MEvent>,
    /// The item and the row's id, or `None` when the row names no item.
    key: Option<(Key, LogId)>,
    /// The store may hold the row already.
    pub check: bool,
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
struct State {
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
        } else if item.quiet() && item.applying == 0 && item.kept.is_none() {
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
            if self.items.get(&key).is_some_and(|item| {
                item.at == Some(id) && item.quiet() && item.applying == 0 && item.kept.is_none()
            }) {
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
    pub(super) fn write(self: &Arc<Self>, entity_type: &str, id: Arc<str>) -> OwnWrite {
        let key = (Arc::from(entity_type), id);
        let mut state = self.state();
        let item = state.items.entry(key.clone()).or_default();
        item.dirty = true;
        item.writing = item.writing.saturating_add(1);
        drop(state);
        OwnWrite {
            rows: self.clone(),
            key,
            sent: None,
            done: false,
        }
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
            if writer == Writer::AnotherHost {
                state.share();
            }
            let Some(key) = key_of(event) else {
                if writer == Writer::AnotherHost {
                    rows.push(Due {
                        event: Cow::Borrowed(event),
                        key: None,
                        check: false,
                    });
                }
                continue;
            };
            let item = state.items.entry(key.clone()).or_default();
            if writer == Writer::ThisHost && item.local.as_ref() == Some(&RowId::of(event)) {
                item.local = None;
            }
            if item.at.is_some_and(|at| id <= at) {
                state.settle(&key);
                continue;
            }
            item.at = Some(id);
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
                Writer::ThisHost if !item.quiet() => {
                    item.kept = Some(Kept::Unchecked(event.clone()));
                    continue;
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
            let (Some(Kept::Unchecked(kept) | Kept::Unapplied(kept)), Some(at)) =
                (item.kept.take(), item.at)
            else {
                continue;
            };
            item.dirty = false;
            item.applying = item.applying.saturating_add(1);
            rows.push(Due {
                event: Cow::Owned(kept),
                key: Some((key, at)),
                check: true,
            });
        }
        drop(state);
        (!rows.is_empty()).then_some(Batch { rows, shared })
    }

    /// The reader is done with `rows`. `settled` tells that the store holds a
    /// row, or that the reader tried to put it there.
    pub(super) fn stored<'a>(&self, rows: impl Iterator<Item = (Due<'a>, bool)>) {
        let mut state = self.state();
        for (due, settled) in rows {
            let Some((key, id)) = due.key else { continue };
            if let Some(item) = state.items.get_mut(&key) {
                item.applying = item.applying.saturating_sub(1);
                // A row read since has taken this one's place.
                if item.at == Some(id) {
                    if item.dirty {
                        // A write ran meanwhile.
                        item.kept = Some(Kept::Unchecked(due.event.into_owned()));
                    } else if !settled {
                        item.kept = Some(Kept::Unapplied(due.event.into_owned()));
                    }
                }
            }
            state.settle(&key);
        }
    }

    /// A snapshot of the log is about to be stored. The reader resumes above
    /// it, so it reads back none of the rows written so far. Returns the items
    /// this host wrote whose rows it had not read back.
    pub(super) fn loading(&self, oldest_unread: Option<LogId>) -> Vec<Key> {
        let mut state = self.state();
        state.floor = oldest_unread;
        let keys: Vec<_> = state.items.keys().cloned().collect();
        let mut written = Vec::new();
        for key in keys {
            if let Some(item) = state.items.get_mut(&key) {
                if !item.quiet() {
                    written.push(key.clone());
                }
                item.local = None;
            }
            state.settle(&key);
        }
        written
    }

    /// The snapshot holds the row `id` for an item. `left_out` tells that
    /// the load leaves the row out of the store, which holds this host's own
    /// copy of the item.
    pub(super) fn loaded(&self, event: &MEvent, id: LogId, writer: Writer, left_out: bool) {
        let mut state = self.state();
        if writer == Writer::AnotherHost {
            state.share();
        }
        let Some(key) = key_of(event) else { return };
        if !left_out
            && state.floor.is_none_or(|floor| id < floor)
            && !state.items.contains_key(&key)
        {
            return;
        }
        let item = state.items.entry(key.clone()).or_default();
        if item.at < Some(id) {
            item.at = Some(id);
            // The host's copy may be of an earlier row, and a write that
            // began before the snapshot may store its row over the
            // snapshot's.
            item.kept = (left_out || item.writing > 0 || item.kept.is_some())
                .then(|| Kept::Unchecked(event.clone()));
        }
        state.settle(&key);
    }
}

/// One write of this host, from before its store change until its row is both
/// written and applied. Dropped before that, its row is not awaited.
pub(super) struct OwnWrite {
    rows: Arc<OwnRows>,
    key: Key,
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
            item.local = Some(row);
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
        if !self.done && self.sent.is_some() && item.local == self.sent {
            item.local = None;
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
        let mut write = rows.write("Item", "e".into());
        write.sending(&event);
        if taken {
            write.done();
        }
        event
    }

    fn read(rows: &OwnRows, id: u64, event: &MEvent, oldest_unread: Option<u64>) {
        rows.expect(oldest_unread.map(LogId));
        let batch = rows.read(std::iter::once((LogId(id), event, Writer::ThisHost)));
        rows.stored(batch.rows.into_iter().map(|due| (due, true)));
        compare_kept(rows);
        rows.pass(oldest_unread.map(LogId));
    }

    /// The reader finds every kept row in the store.
    fn compare_kept(rows: &OwnRows) {
        while let Some(batch) = rows.take_kept() {
            rows.stored(batch.rows.into_iter().map(|due| (due, true)));
        }
    }

    /// A host runs for months, so an item must cost nothing once its rows are
    /// read, whatever happened to its writes.
    #[test]
    fn nothing_is_remembered_of_an_item_whose_rows_were_read() {
        let rows = Arc::<OwnRows>::default();
        rows.follow();
        let earlier = write(&rows, 1, true);
        write(&rows, 0, false);
        assert!(rows.state().items.is_empty(), "after a refused write");
        read(&rows, 1, &earlier, None);
        read(&rows, 2, &write(&rows, 2, true), None);
        assert!(rows.state().items.is_empty(), "after rows read in order");

        read(&rows, 9, &write(&rows, 3, true), Some(5));
        assert_eq!(rows.state().items.len(), 1, "while a lower id may follow");
        read(&rows, 5, &row(4), None);
        assert!(rows.state().items.is_empty(), "once none can");

        let running = rows.write("Item", "e".into());
        read(&rows, 10, &row(5), None);
        assert_eq!(rows.state().items.len(), 1, "while a write runs");
        running.done();
        compare_kept(&rows);
        assert!(
            rows.state().items.is_empty(),
            "once it has ended and the reader has compared the row"
        );

        write(&rows, 5, true);
        rows.loading(None);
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
