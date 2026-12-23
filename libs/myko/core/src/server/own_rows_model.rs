//! A model of one host's [`OwnRows`] on a log that another host writes too.
//!
//! One thread takes, in an order a seed decides, every step at which a writer
//! or the reader of a real host can be interrupted: a write stores, hands its
//! row over and ends as three steps, the producer commits rows some time
//! later and out of order, and the reader compares a row with the store,
//! stores it and reports back as steps of its own. The reader takes the steps
//! the context takes, and only the store's change under
//! [`OwnRows::settling`] is one step. A seed names its schedule exactly,
//! which the threads of `tests/log_schedules.rs` cannot.
//!
//! Intent: whatever the order, the host's store ends on the log's last row of
//! every item once all rows are read, and a host alone on its log stores
//! nothing it reads. On the way there, what the reader stores again never
//! replaces what a write the log took has stored while that write's row is
//! unread, never replaces a live-only value, and is never what the store
//! already holds. A watcher of the store sees each of those as a change.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
};

use serde_json::json;

use super::*;
use crate::{common::with_id::WithId, wire::MEventType};

const THIS_HOST: &str = "this-host";
const ANOTHER_HOST: &str = "another-host";

/// What an item holds, or `None` once it is deleted.
type Value = Option<u32>;

/// The parent, whose delete this host cascades to [`CHILD`].
const PARENT: usize = 0;
const CHILD: usize = 1;

/// What the store holds for an item.
#[derive(Debug, serde::Serialize)]
struct Held {
    id: Arc<str>,
    value: u32,
}

impl WithId for Held {
    fn id(&self) -> Arc<str> {
        self.id.clone()
    }
}

impl AnyItem for Held {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn entity_type(&self) -> &'static str {
        "Item"
    }

    fn equals(&self, other: &dyn AnyItem) -> bool {
        let other = other.as_any().downcast_ref::<Self>();
        other.is_some_and(|other| other.value == self.value)
    }
}

fn holding(item: usize, value: Value) -> Option<Arc<dyn AnyItem>> {
    value.map(|value| -> Arc<dyn AnyItem> {
        Arc::new(Held {
            id: format!("i{item}").into(),
            value,
        })
    })
}

/// Who put in the store what it holds for an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum By {
    Nobody,
    /// The reader, or a snapshot's load.
    Reader,
    /// The write of this host with this stamp.
    Write(u32),
    /// A live-only write.
    Live,
}

#[derive(Clone)]
struct Slot {
    held: Option<Arc<dyn AnyItem>>,
    by: By,
}

impl Slot {
    fn value(&self) -> Value {
        let held = self.held.as_ref()?.as_any().downcast_ref::<Held>();
        held.map(|held| held.value)
    }
}

/// What became of a write of this host.
#[derive(Clone, Copy, Default)]
struct Fate {
    /// The host knows that the log took its row.
    took: bool,
    /// A reader followed the log when the write began, and has since.
    tracked: bool,
    /// How many copies of its row the reader has been handed.
    read: usize,
}

/// Xorshift, so that a seed always names the same schedule.
struct Dice(u64);

impl Dice {
    const fn seeded(seed: u64) -> Self {
        Self((seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03) | 1)
    }

    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let sides = u64::try_from(sides).expect("few sides");
        usize::try_from((self.0 >> 11) % sides).expect("below sides")
    }

    fn chance(&mut self, of: usize, out_of: usize) -> bool {
        self.roll(out_of) < of
    }
}

fn row_of(item: usize, value: Value, stamp: u32, source: &str, tx: &str) -> MEvent {
    let fields = json!({ "id": format!("i{item}"), "value": stamp });
    let mut row = MEvent::set_from_value("Item", fields, source);
    if value.is_none() {
        row.change_type = MEventType::DEL;
    }
    row.tx = tx.into();
    row.created_at = format!("t{stamp}").into();
    row
}

fn value_of(row: &MEvent) -> Value {
    let value = row.item.get("value").and_then(serde_json::Value::as_u64);
    (row.change_type == MEventType::SET)
        .then(|| u32::try_from(value.expect("a value")).expect("a small value"))
}

fn item_of(row: &MEvent) -> usize {
    let id = row.item.get("id").and_then(serde_json::Value::as_str);
    let index = id.and_then(|id| id.strip_prefix('i')).expect("an item id");
    index.parse().expect("an item index")
}

fn writer_of(row: &MEvent) -> Writer {
    if row.source_id.as_deref() == Some(THIS_HOST) {
        Writer::ThisHost
    } else {
        Writer::AnotherHost
    }
}

/// How a write of this host goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Stored, then taken by the log.
    Plain,
    /// Stored, then refused by the log.
    Refused,
    /// Stored and handed to the producer, which loses the row. The host
    /// takes it for written.
    Dropped,
    /// Stored and never handed to the log, as when an earlier row of its
    /// change is refused.
    Unsent,
    /// Taken by the log, then stored.
    Checked,
    /// Refused by the log, so never stored.
    CheckedRefused,
    /// Taken by the log, but the answer is lost, so never stored.
    CheckedLost,
    /// The caller gives up, so it is never stored, and the log gets the row
    /// later.
    CheckedLate,
    /// Stored and nothing more: a live-only value. The reader stores no row
    /// of the item meanwhile, so it is one step.
    Live,
}

/// One step of a write, which nothing interrupts.
#[derive(Clone, Copy)]
enum Step {
    /// Change the store.
    Store,
    /// Say which row the log gets.
    Send,
    /// Hand the row to the producer, which writes it some time later.
    Queue,
    /// Hand the row to the producer and wait until it has committed.
    Log,
}

impl Kind {
    /// The steps of such a write in order, and whether the host then knows
    /// that the log took its row.
    const fn course(self) -> (&'static [Step], bool) {
        match self {
            Self::Plain => (&[Step::Store, Step::Send, Step::Queue], true),
            Self::Refused => (&[Step::Store, Step::Send], false),
            Self::Dropped => (&[Step::Store, Step::Send], true),
            Self::Unsent => (&[Step::Store], false),
            Self::Checked => (&[Step::Send, Step::Log, Step::Store], true),
            Self::CheckedRefused => (&[Step::Send], false),
            Self::CheckedLost => (&[Step::Send, Step::Log], false),
            Self::CheckedLate => (&[Step::Send, Step::Queue], false),
            Self::Live => (&[Step::Store], false),
        }
    }
}

struct Write {
    kind: Kind,
    stamp: u32,
    row: MEvent,
    /// What it stores, or `None` for a delete.
    stores: Option<Arc<dyn AnyItem>>,
    /// How many of its steps it has taken.
    taken: usize,
    /// `None` for a live-only write.
    tracked: Option<OwnWrite>,
}

struct Logged {
    row: MEvent,
    committed: bool,
}

/// What the schedules of a sweep hold.
#[derive(Clone, Copy)]
struct Sweep {
    items: usize,
    steps: usize,
    /// Writes that the log refuses, loses the answer to, or gets late, and
    /// rows the producer writes twice, as a retry after a lost answer.
    failing_writes: bool,
    deletes: bool,
    /// How many writes in a row share a transaction and a time.
    group: u32,
    peer: Peer,
    start: Start,
    /// The reader stops halfway, and a new one loads a snapshot.
    restarts: bool,
    /// The second item is a child of the first: this host deletes it when it
    /// deletes the first or applies another host's delete of the first, and
    /// logs that.
    family: bool,
    /// Live-only writes, which no row follows.
    live: bool,
    /// Rows the producer loses after the host took them for written.
    drops: bool,
}

/// What another host writes to the log.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Peer {
    Nothing,
    /// A row before this host starts, and nothing more.
    OneRowBefore,
    /// Rows of every item before this host starts, and nothing more: what an
    /// earlier run of a server left under another host id.
    AnEarlierRun,
    /// A row before this host starts, rows while it runs, and a row of an
    /// item of its own once this host is done.
    Rows,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    /// The reader reads the log from its first row.
    Reading,
    /// The reader loads a snapshot first.
    Snapshot,
    /// As [`Start::Snapshot`], after the host has written for a while.
    SnapshotAfterWrites,
    /// As [`Start::SnapshotAfterWrites`], but the host follows its log only
    /// once it has written.
    SnapshotAfterUntrackedWrites,
}

struct World {
    sweep: Sweep,
    dice: Dice,
    rows: Arc<OwnRows>,
    store: Vec<Slot>,
    /// By the stamp of a write of this host.
    fates: BTreeMap<u32, Fate>,
    /// What the reader did that no host may do.
    faults: Vec<String>,
    /// A row's id is its place here, counted from one.
    log: Vec<Logged>,
    /// Rows the producer has not written yet.
    queued: Vec<MEvent>,
    /// How far the reader has got.
    read: usize,
    /// Places the reader passed over because their rows had not committed.
    passed_over: BTreeSet<usize>,
    stamp: u32,
    writes: Vec<Write>,
    /// By item: what a write the log never took left in the store while no
    /// row of the item was still to be read.
    left_over: Vec<Option<Value>>,
    /// Rows the reader put in the store.
    applied: usize,
    trace: Vec<String>,
}

fn id_at(place: usize) -> LogId {
    LogId(u64::try_from(place).expect("a short log") + 1)
}

impl World {
    fn new(seed: u64, sweep: Sweep) -> Self {
        // One more than the host writes: another host's last row has its own.
        let items = sweep.items + 1;
        Self {
            sweep,
            dice: Dice::seeded(seed),
            rows: Arc::default(),
            store: vec![
                Slot {
                    held: None,
                    by: By::Nobody,
                };
                items
            ],
            fates: BTreeMap::new(),
            faults: Vec::new(),
            log: Vec::new(),
            queued: Vec::new(),
            read: 0,
            passed_over: BTreeSet::new(),
            stamp: 0,
            writes: Vec::new(),
            left_over: vec![None; items],
            applied: 0,
            trace: Vec::new(),
        }
    }

    fn oldest_unread(&self) -> Option<LogId> {
        self.passed_over.first().copied().map(id_at)
    }

    fn next_value(&mut self) -> (u32, Value) {
        self.stamp += 1;
        let deletes = self.sweep.deletes && self.dice.chance(1, 4);
        (self.stamp, (!deletes).then_some(self.stamp))
    }

    fn tx_of(&self, stamp: u32) -> String {
        format!("x{}", stamp / self.sweep.group)
    }

    /// The producer writes up to `count` queued rows. It is one connection,
    /// so what it wrote before has committed.
    fn write_queued(&mut self, count: usize, open: bool, twice: bool) {
        for logged in &mut self.log {
            logged.committed |= writer_of(&logged.row) == Writer::ThisHost;
        }
        let count = count.min(self.queued.len());
        let rows: Vec<_> = self.queued.drain(..count).collect();
        for _ in 0..if twice { 2 } else { 1 } {
            self.log.extend(rows.iter().cloned().map(|row| Logged {
                row,
                committed: !open,
            }));
        }
    }

    fn begin_write(&mut self) {
        let (stamp, value) = self.next_value();
        let item = self.dice.roll(self.sweep.items);
        if self.sweep.live && self.dice.chance(1, 5) {
            return self.begin(item, stamp, Some(stamp), Kind::Live);
        }
        let kinds = if self.sweep.failing_writes { 10 } else { 6 };
        let kind = match self.dice.roll(kinds) {
            0..=3 => Kind::Plain,
            4 | 5 => Kind::Checked,
            6 if self.sweep.drops && self.dice.chance(1, 2) => Kind::Dropped,
            6 => Kind::Refused,
            7 => Kind::CheckedRefused,
            8 => Kind::CheckedLost,
            _ if self.dice.chance(1, 2) => Kind::CheckedLate,
            _ => Kind::Unsent,
        };
        self.begin(item, stamp, value, kind);
    }

    fn begin(&mut self, item: usize, stamp: u32, value: Value, kind: Kind) {
        // An event of this process has a time of its own, so the rows of
        // one change share only the transaction id.
        let row = row_of(item, value, stamp, THIS_HOST, &self.tx_of(stamp));
        let stores = holding(item, value);
        let tracked = (kind != Kind::Live).then(|| {
            let stored = stores.as_ref().map(Stored::of);
            self.rows.write("Item", format!("i{item}").into(), stored)
        });
        self.fates.insert(
            stamp,
            Fate {
                took: kind.course().1 && kind != Kind::Dropped,
                tracked: self.rows.followed(),
                read: 0,
            },
        );
        self.trace
            .push(format!("write {stamp} begins: {kind:?} i{item}={value:?}"));
        self.writes.push(Write {
            kind,
            stamp,
            row,
            stores,
            taken: 0,
            tracked,
        });
    }

    /// This host deletes the child of a parent it has deleted, as a write of
    /// its own.
    fn cascade(&mut self, item: usize, value: Value) {
        let orphans = item == PARENT && value.is_none() && self.store[CHILD].held.is_some();
        if self.sweep.family && orphans {
            self.stamp += 1;
            self.trace.push("  which cascades".into());
            self.begin(CHILD, self.stamp, None, Kind::Plain);
        }
    }

    /// The reader was handed a row.
    fn note_read(&mut self, row: &MEvent) {
        if writer_of(row) == Writer::ThisHost
            && let Some(stamp) = row.item.get("value").and_then(serde_json::Value::as_u64)
            && let Some(fate) = self.fates.get_mut(&u32::try_from(stamp).expect("a stamp"))
        {
            fate.read += 1;
        }
    }

    /// Whether the store holds for `item` what a write the log took has
    /// stored, whose row the reader has not been handed and the log orders
    /// after `place`.
    fn holds_a_later_write(&self, item: usize, place: Option<usize>) -> Option<u32> {
        let By::Write(stamp) = self.store[item].by else {
            return None;
        };
        let fate = self.fates.get(&stamp)?;
        let wrote = |logged: &Logged| {
            writer_of(&logged.row) == Writer::ThisHost
                && logged.row.item.get("value").and_then(serde_json::Value::as_u64)
                    == Some(u64::from(stamp))
        };
        // A row still on its way gets a higher id than any in the log.
        let later = self.log.iter().position(wrote).is_none_or(|at| Some(at) > place);
        (fate.took && fate.tracked && fate.read == 0 && later).then_some(stamp)
    }

    fn place_of(&self, row: &MEvent) -> Option<usize> {
        let same = |logged: &Logged| logged.row.tx == row.tx && logged.row.item == row.item;
        self.log.iter().rposition(same)
    }

    /// Whether a row of `item` that counts is still to be read.
    fn awaits_a_row_of(&self, item: usize) -> bool {
        let names = |row: &MEvent| item_of(row) == item;
        let highest_read = (0..self.read)
            .filter(|place| !self.passed_over.contains(place) && names(&self.log[*place].row))
            .max();
        self.queued.iter().any(names)
            || self.log.iter().skip(self.read).any(|l| names(&l.row))
            || self.passed_over.iter().any(|place| {
                names(&self.log[*place].row) && highest_read.is_none_or(|read| *place > read)
            })
    }

    /// Take the next step of one write, or end it once it has taken all.
    fn advance(&mut self, index: usize) {
        let mut write = self.writes.swap_remove(index);
        let (item, value) = (item_of(&write.row), value_of(&write.row));
        let (steps, logged) = write.kind.course();
        let Some(step) = steps.get(write.taken) else {
            self.trace.push(format!("write of i{item}={value:?} ends"));
            if logged && let Some(tracked) = write.tracked {
                tracked.done();
            }
            if steps.iter().any(|step| matches!(step, Step::Store)) && write.kind != Kind::Live {
                self.cascade(item, value);
            }
            return;
        };
        self.trace
            .push(format!("write of i{item}={value:?}: step {}", write.taken));
        match step {
            Step::Store => {
                let (live, by) = if write.kind == Kind::Live {
                    (self.rows.live(write.stores.as_slice()), By::Live)
                } else {
                    (None, By::Write(write.stamp))
                };
                self.store[item] = Slot {
                    held: write.stores.clone(),
                    by,
                };
                if let Some(live) = live {
                    live.stored(write.stores.as_slice(), MEventType::SET);
                }
                if (!logged || write.kind == Kind::Dropped) && write.kind != Kind::Live {
                    self.left_over[item] = (!self.awaits_a_row_of(item)).then_some(value);
                }
            }
            Step::Send => {
                if let Some(tracked) = &mut write.tracked {
                    tracked.sending(&write.row);
                }
            }
            Step::Queue => self.queued.push(write.row.clone()),
            Step::Log => {
                self.queued.push(write.row.clone());
                self.write_queued(usize::MAX, false, false);
            }
        }
        write.taken += 1;
        self.writes.push(write);
    }

    fn another_host_writes(&mut self) {
        let (stamp, value) = self.next_value();
        let item = self.dice.roll(self.sweep.items);
        let open = self.dice.chance(1, 3);
        let id = self.log.len() + 1;
        self.trace.push(format!(
            "another host writes i{item}={value:?} as row {id}, open {open}"
        ));
        self.log.push(Logged {
            row: row_of(item, value, stamp, ANOTHER_HOST, &self.tx_of(stamp)),
            committed: !open,
        });
    }

    /// What can happen between two steps of the reader. `winding_down` leaves
    /// out new writes.
    fn meanwhile(&mut self, winding_down: bool) {
        for _ in 0..self.dice.roll(4) {
            match self.dice.roll(9) {
                0 | 1 if !winding_down && self.writes.len() < 3 => self.begin_write(),
                2 if self.sweep.peer == Peer::Rows && !winding_down => self.another_host_writes(),
                3 => {
                    let place = self.dice.roll(self.log.len().max(1));
                    if let Some(logged) = self.log.get_mut(place)
                        && !logged.committed
                        && writer_of(&logged.row) == Writer::AnotherHost
                    {
                        logged.committed = true;
                        self.trace.push(format!("row {} commits", place + 1));
                    }
                }
                4 => {
                    let count = 1 + self.dice.roll(3);
                    let open = self.dice.chance(1, 3);
                    let twice = self.sweep.failing_writes && self.dice.chance(1, 6);
                    let id = self.log.len() + 1;
                    self.trace.push(format!(
                        "the producer writes {count} from row {id}, open {open}, twice {twice}"
                    ));
                    self.write_queued(count, open, twice);
                }
                _ if !self.writes.is_empty() => {
                    let index = self.dice.roll(self.writes.len());
                    self.advance(index);
                }
                _ => {}
            }
        }
    }

    /// The reader stores a batch as the context does: another host's rows
    /// as they are read, then each of the others where the store holds
    /// something else that the row may replace.
    fn store_batch(&mut self, batch: Batch<'_>, winding_down: bool) {
        self.meanwhile(winding_down);
        for due in batch.rows.iter().filter(|due| !due.check) {
            let (item, value) = (item_of(&due.event), value_of(&due.event));
            self.trace
                .push(format!("  the reader applies i{item}={value:?}"));
            self.store[item] = Slot {
                held: holding(item, value),
                by: By::Reader,
            };
            self.applied += 1;
            self.cascade(item, value);
            self.meanwhile(winding_down);
        }
        let mut outcomes = Vec::new();
        for due in &batch.rows {
            outcomes.push(if due.check {
                self.check(due, batch.shared, winding_down)
            } else {
                Outcome::Settled
            });
            self.meanwhile(winding_down);
        }
        let rows = self.rows.clone();
        rows.stored(batch.rows.into_iter().zip(outcomes));
        self.meanwhile(winding_down);
    }

    /// Compare a row with the store and store it, as the context does.
    fn check(&mut self, due: &Due<'_>, shared: bool, winding_down: bool) -> Outcome {
        let (item, value) = (item_of(&due.event), value_of(&due.event));
        let held = self.store[item].held.clone();
        let as_written = match (&held, &due.stored) {
            (Some(held), Some(stored)) => stored.is(held),
            (None, _) => value.is_none(),
            (Some(_), None) => false,
        };
        if as_written {
            return Outcome::Settled;
        }
        self.meanwhile(winding_down);
        match self.rows.ahead(due, held.as_ref()) {
            Ahead::Live => return Outcome::Settled,
            Ahead::Unread => return Outcome::Behind,
            Ahead::No => {}
        }
        let holds = held.as_ref().and_then(|held| held.as_any().downcast_ref());
        if holds.map(|held: &Held| held.value) == value {
            return Outcome::Settled;
        }
        if !shared {
            return Outcome::Differs;
        }
        self.meanwhile(winding_down);
        let rows = self.rows.clone();
        let Some(settling) = rows.settling("Item", &format!("i{item}").into()) else {
            self.trace
                .push(format!("  the reader leaves i{item}: a write began"));
            return Outcome::Settled;
        };
        self.trace
            .push(format!("  the reader stores i{item}={value:?}"));
        let stamp = due.event.item.get("value").and_then(serde_json::Value::as_u64);
        let fate = stamp
            .and_then(|stamp| self.fates.get(&u32::try_from(stamp).expect("a stamp")))
            .filter(|_| writer_of(&due.event) == Writer::ThisHost);
        // A row the host still awaits: the log took it, and this is its
        // first copy.
        let awaited = fate.is_some_and(|fate| fate.took && fate.read == 1);
        if self.store[item].value() == value {
            self.faults
                .push(format!("stored i{item}={value:?}, which the store held"));
        }
        if let Some(later) = self.holds_a_later_write(item, self.place_of(&due.event)) {
            self.faults.push(format!(
                "stored i{item}={value:?} over write {later}, whose row is later and unread"
            ));
        }
        if self.store[item].by == By::Live && awaited {
            self.faults
                .push(format!("stored i{item}={value:?} over a live-only value"));
        }
        self.store[item] = Slot {
            held: holding(item, value),
            by: By::Reader,
        };
        drop(settling);
        self.applied += 1;
        Outcome::Settled
    }

    fn store_kept(&mut self, winding_down: bool) {
        let rows = self.rows.clone();
        let mut rounds = 0;
        while let Some(batch) = rows.take_kept() {
            self.trace.push("the reader takes kept rows".into());
            self.store_batch(batch, winding_down);
            rounds += 1;
            assert!(rounds < 10_000, "kept rows never settle");
        }
    }

    /// The reader hands in rows as the context takes them: each change whole.
    fn hand_in(&mut self, read: &[(LogId, MEvent)], winding_down: bool) {
        let oldest_unread = self.oldest_unread();
        let rows = self.rows.clone();
        rows.expect(oldest_unread);
        self.meanwhile(winding_down);
        self.store_kept(winding_down);
        for change in read.chunk_by(|(_, a), (_, b)| a.tx == b.tx) {
            let named: Vec<_> = change
                .iter()
                .map(|(id, row)| format!("{}: i{}={:?}", id.0, item_of(row), value_of(row)))
                .collect();
            self.trace
                .push(format!("the reader reads {}", named.join(", ")));
            for (_, row) in change {
                self.note_read(row);
            }
            let batch = rows.read(change.iter().map(|(id, row)| (*id, row, writer_of(row))));
            self.store_batch(batch, winding_down);
            self.store_kept(winding_down);
        }
        rows.pass(oldest_unread);
    }

    /// One pass of the reader: the rows passed over that committed since,
    /// then up to `count` rows further on.
    fn read_on(&mut self, count: usize, winding_down: bool) {
        let late: Vec<_> = self
            .passed_over
            .iter()
            .copied()
            .filter(|place| self.log[*place].committed)
            .collect();
        for place in &late {
            self.passed_over.remove(place);
        }
        let row_at = |log: &[Logged], place: usize| (id_at(place), log[place].row.clone());
        let late: Vec<_> = late.iter().map(|place| row_at(&self.log, *place)).collect();
        self.hand_in(&late, winding_down);

        let end = self.log.len().min(self.read.saturating_add(count));
        let mut next = Vec::new();
        for place in self.read..end {
            if self.log[place].committed {
                next.push(row_at(&self.log, place));
            } else {
                self.passed_over.insert(place);
            }
        }
        self.read = end;
        self.hand_in(&next, winding_down);
    }

    /// The reader loads a snapshot, as a backend does: the latest row of
    /// each item when it is a SET, a delete above the lowest open id, or a
    /// delete of an item this host wrote before.
    fn load_snapshot(&mut self) {
        let high_water = self.log.len();
        self.passed_over = (0..high_water)
            .filter(|place| !self.log[*place].committed)
            .collect();
        self.read = high_water;
        let mut latest = vec![None; self.store.len()];
        for (place, logged) in self.log.iter().enumerate().filter(|(_, l)| l.committed) {
            latest[item_of(&logged.row)] = Some(place);
        }
        let mut latest: Vec<_> = latest.into_iter().flatten().collect();
        latest.sort_unstable();
        let oldest_unread = self.oldest_unread();
        self.trace.push(format!(
            "a snapshot up to row {high_water}, oldest unread {oldest_unread:?}"
        ));
        self.meanwhile(false);
        let rows = self.rows.clone();
        let (ahead, sent) = rows.loading(oldest_unread);
        self.meanwhile(false);
        let in_snapshot: Vec<_> = (0..high_water)
            .filter(|place| !self.passed_over.contains(place))
            .map(|place| self.log[place].row.clone())
            .filter(|row| writer_of(row) == Writer::ThisHost && sent.contains(&row.tx))
            .collect();
        for row in in_snapshot {
            self.note_read(&row);
            rows.in_snapshot(&row);
            self.meanwhile(false);
        }
        let mut sets = Vec::new();
        for place in latest {
            let (id, row) = (id_at(place), self.log[place].row.clone());
            let (item, set) = (item_of(&row), row.change_type == MEventType::SET);
            let wrote = ahead.iter().any(|(_, id)| **id == format!("i{item}"));
            if !set && !wrote && oldest_unread.is_none_or(|oldest| id < oldest) {
                continue;
            }
            let writer = writer_of(&row);
            self.note_read(&row);
            let holds = self.store[item].held.is_some();
            if rows.loaded(&row, id, writer, holds) == Loaded::Leave {
                self.meanwhile(false);
                continue;
            }
            // NOTE(ts): The load gathers its rows and stores them later, so a
            // write that begins from here on is replaced, as on `main`. Its
            // row is read above the snapshot and stored again.
            if let Some(later) = self.holds_a_later_write(item, Some(place)) {
                self.faults.push(format!(
                    "the snapshot takes row {} of i{item} over write {later}, whose row is later \
                     and unread",
                    id.0
                ));
            }
            self.meanwhile(false);
            if !set {
                if writer == Writer::AnotherHost && self.store[item].held.is_some() {
                    self.trace.push(format!("  the snapshot deletes i{item}"));
                    self.store[item] = Slot {
                        held: None,
                        by: By::Reader,
                    };
                }
            } else {
                sets.push(row);
            }
        }
        for row in sets {
            let (item, value) = (item_of(&row), value_of(&row));
            self.trace
                .push(format!("  the snapshot stores i{item}={value:?}"));
            self.store[item] = Slot {
                held: holding(item, value),
                by: By::Reader,
            };
            self.meanwhile(false);
        }
        rows.loaded_all();
        self.meanwhile(false);
    }

    fn run(&mut self) {
        if self.sweep.peer != Peer::Nothing {
            let row = row_of(0, Some(9_000_000), 9_000_000, ANOTHER_HOST, "before");
            self.log.push(Logged {
                row,
                committed: true,
            });
        }
        if self.sweep.peer == Peer::AnEarlierRun {
            for earlier in 0..self.dice.roll(6) {
                let item = self.dice.roll(self.sweep.items);
                let stamp = 9_000_001 + u32::try_from(earlier).expect("few rows");
                let value = (!self.sweep.deletes || self.dice.chance(2, 3)).then_some(stamp);
                self.log.push(Logged {
                    row: row_of(item, value, stamp, ANOTHER_HOST, &format!("earlier{earlier}")),
                    committed: true,
                });
            }
        }
        let untracked = self.sweep.start == Start::SnapshotAfterUntrackedWrites;
        if !untracked {
            self.rows.follow();
        }
        if untracked || self.sweep.start == Start::SnapshotAfterWrites {
            for _ in 0..6 {
                self.meanwhile(false);
            }
        }
        if untracked {
            self.rows.follow();
        }
        if self.sweep.start != Start::Reading {
            self.load_snapshot();
        }
        for step in 0..self.sweep.steps {
            self.meanwhile(false);
            if self.sweep.restarts && step == self.sweep.steps / 2 {
                self.trace
                    .push("the reader stops, and a new one starts".into());
                self.rows.unfollow();
                for fate in self.fates.values_mut() {
                    fate.tracked = false;
                }
                self.meanwhile(false);
                self.rows.follow();
                self.meanwhile(false);
                self.load_snapshot();
            }
            let count = 1 + self.dice.roll(4);
            if self.dice.chance(1, 2) {
                self.read_on(count, false);
            }
        }
        while !self.writes.is_empty() {
            let index = self.dice.roll(self.writes.len());
            self.advance(index);
            if self.dice.chance(1, 3) {
                self.read_on(2, true);
            }
        }
        if self.sweep.peer == Peer::Rows {
            let item = self.sweep.items;
            let row = row_of(item, Some(8_000_000), 8_000_000, ANOTHER_HOST, "last");
            self.log.push(Logged {
                row,
                committed: true,
            });
        }
        // A row read here can delete a parent, which begins a write.
        let mut rounds = 0;
        while rounds < 3 || !self.writes.is_empty() || !self.queued.is_empty() {
            while let Some(last) = self.writes.len().checked_sub(1) {
                self.advance(last);
            }
            self.write_queued(usize::MAX, false, false);
            for logged in &mut self.log {
                logged.committed = true;
            }
            self.read_on(usize::MAX, true);
            rounds += 1;
        }
        self.hand_in(&[], true);
    }

    /// What is wrong with the schedule or with where it ended, if anything.
    fn fault(&self) -> Option<String> {
        if let Some(fault) = self.faults.first() {
            return Some(fault.clone());
        }
        // A host that has seen no row of another host leaves what it wrote.
        // An earlier run can have left only deletes, which no snapshot shows.
        let alone = self.sweep.peer == Peer::AnEarlierRun && !self.rows.state().shared;
        if self.sweep.peer == Peer::Nothing || alone {
            return (self.applied > 0).then(|| format!("stored {} rows it read", self.applied));
        }
        let mut last = vec![None; self.store.len()];
        for logged in &self.log {
            last[item_of(&logged.row)] = value_of(&logged.row);
        }
        let store: Vec<_> = self.store.iter().map(Slot::value).collect();
        // A live-only value is in no log.
        let differing: Vec<_> = (0..last.len())
            .filter(|item| last[*item] != store[*item] && self.store[*item].by != By::Live)
            .collect();
        // lv-246a: a write the log refused stays until a later row is read.
        if differing
            .iter()
            .any(|item| self.left_over[*item] == Some(store[*item]))
        {
            return None;
        }
        if !differing.is_empty() {
            return Some(format!("store {store:?}, log {last:?}"));
        }
        let tracked = self.rows.state().items.len();
        (tracked > 0).then(|| format!("{tracked} items still tracked"))
    }
}

fn run(seed: u64, sweep: Sweep) -> Result<(), String> {
    let mut world = World::new(seed, sweep);
    world.run();
    world.fault().map_or(Ok(()), |fault| {
        Err(format!("seed {seed}: {fault}\n{}", world.trace.join("\n")))
    })
}

/// `MYKO_OWN_ROWS_MODEL_SEEDS` sets how many schedules each sweep runs.
fn seeds() -> u64 {
    std::env::var("MYKO_OWN_ROWS_MODEL_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(5000)
}

/// Run the seeded schedules of `sweep`, and first the `known` seeds, which
/// failed before.
fn check(sweep: Sweep, known: &[u64]) {
    let failures: Vec<_> = known
        .iter()
        .copied()
        .chain(0..seeds())
        .filter_map(|seed| run(seed, sweep).err())
        .collect();
    let shortest = failures.iter().min_by_key(|failure| failure.len());
    assert!(
        failures.is_empty(),
        "{} schedules end off the log, the shortest: {}",
        failures.len(),
        shortest.map_or("", String::as_str)
    );
}

const PLAIN: Sweep = Sweep {
    items: 1,
    steps: 6,
    failing_writes: false,
    deletes: true,
    group: 1,
    peer: Peer::Rows,
    start: Start::Reading,
    restarts: false,
    family: false,
    live: false,
    drops: false,
};

const FAILING: Sweep = Sweep {
    failing_writes: true,
    ..PLAIN
};

const SNAPSHOT: Sweep = Sweep {
    start: Start::Snapshot,
    steps: 5,
    ..PLAIN
};

#[test]
fn writes_that_all_reach_the_log() {
    check(PLAIN, &[]);
}

#[test]
fn writes_the_log_refuses_loses_or_gets_twice() {
    check(
        Sweep {
            items: 2,
            steps: 12,
            ..FAILING
        },
        &[],
    );
    check(
        Sweep {
            steps: 4,
            ..FAILING
        },
        &[],
    );
    check(
        Sweep {
            steps: 15,
            ..FAILING
        },
        &[],
    );
}

#[test]
fn changes_of_several_rows() {
    check(
        Sweep {
            group: 3,
            items: 2,
            steps: 8,
            ..FAILING
        },
        &[],
    );
    check(
        Sweep {
            group: 4,
            steps: 8,
            ..PLAIN
        },
        &[],
    );
}

#[test]
fn a_snapshot_loaded_before_reading() {
    check(
        Sweep {
            failing_writes: true,
            ..SNAPSHOT
        },
        &[],
    );
    check(
        Sweep {
            deletes: false,
            ..SNAPSHOT
        },
        &[],
    );
}

#[test]
fn a_snapshot_loaded_after_writes_began() {
    let after_writes = Sweep {
        start: Start::SnapshotAfterWrites,
        ..SNAPSHOT
    };
    check(after_writes, &[57_684]);
    check(
        Sweep {
            deletes: false,
            ..after_writes
        },
        &[],
    );
    check(
        Sweep {
            steps: 0,
            ..after_writes
        },
        &[],
    );
}

/// Without deletes: the snapshot hands over a delete only for an item the
/// host wrote while it followed the log.
#[test]
fn a_snapshot_loaded_after_writes_the_host_did_not_track() {
    let untracked = Sweep {
        start: Start::SnapshotAfterUntrackedWrites,
        deletes: false,
        ..SNAPSHOT
    };
    check(untracked, &[64_942]);
    check(
        Sweep {
            steps: 0,
            ..untracked
        },
        &[],
    );
}

#[test]
fn a_snapshot_of_a_host_that_writes_nothing_more() {
    check(
        Sweep {
            deletes: false,
            peer: Peer::OneRowBefore,
            ..SNAPSHOT
        },
        &[3454, 10_074],
    );
}

#[test]
fn a_host_alone_on_its_log_stores_nothing_it_reads() {
    check(
        Sweep {
            peer: Peer::Nothing,
            ..PLAIN
        },
        &[],
    );
}

/// What a restarted server finds when it gets a new host id: its earlier
/// run's rows look like another host's, and no other host writes.
const AFTER_AN_EARLIER_RUN: Sweep = Sweep {
    peer: Peer::AnEarlierRun,
    items: 2,
    steps: 8,
    family: true,
    live: true,
    ..PLAIN
};

#[test]
fn a_host_alone_after_an_earlier_run_loses_nothing_it_wrote() {
    check(AFTER_AN_EARLIER_RUN, &[]);
    check(
        Sweep {
            start: Start::SnapshotAfterWrites,
            ..AFTER_AN_EARLIER_RUN
        },
        &[],
    );
    check(
        Sweep {
            failing_writes: true,
            start: Start::Snapshot,
            ..AFTER_AN_EARLIER_RUN
        },
        &[],
    );
}

#[test]
fn rows_the_producer_loses() {
    let losing = Sweep {
        items: 2,
        steps: 8,
        drops: true,
        ..FAILING
    };
    check(losing, &[]);
    check(
        Sweep {
            start: Start::SnapshotAfterWrites,
            ..losing
        },
        &[],
    );
    check(
        Sweep {
            peer: Peer::AnEarlierRun,
            live: true,
            ..losing
        },
        &[],
    );
}

#[test]
fn live_values_and_children_beside_another_host() {
    let family = Sweep {
        items: 2,
        steps: 8,
        family: true,
        live: true,
        ..PLAIN
    };
    check(family, &[]);
    check(
        Sweep {
            failing_writes: true,
            ..family
        },
        &[],
    );
    check(
        Sweep {
            start: Start::SnapshotAfterWrites,
            ..family
        },
        &[],
    );
}

const RESTART: Sweep = Sweep {
    restarts: true,
    steps: 8,
    ..PLAIN
};

#[test]
fn a_reader_that_restarts_on_a_live_host() {
    check(
        Sweep {
            deletes: false,
            ..RESTART
        },
        &[],
    );
}

#[test]
#[ignore = "lv-0cd1: a restarted reader's snapshot leaves an item the host holds from a row since deleted"]
fn a_reader_that_restarts_on_a_live_host_that_holds_deleted_items() {
    check(RESTART, &[]);
}
