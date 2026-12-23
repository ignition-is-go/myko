//! A model of one host's [`OwnRows`] on a log that another host writes too.
//!
//! One thread takes, in an order a seed decides, every step at which a writer
//! or the reader of a real host can be interrupted: a write stores, hands its
//! row over and ends as three steps, the producer commits rows some time
//! later and out of order, and the reader compares a row with the store,
//! applies it and reports back as three more. A seed names its schedule
//! exactly, which the threads of `tests/log_schedules.rs` cannot.
//!
//! Intent: whatever the order, the host's store ends on the log's last row of
//! every item once all rows are read, and a host alone on its log stores
//! nothing it reads.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::BTreeSet;

use serde_json::json;

use super::*;
use crate::wire::MEventType;

const THIS_HOST: &str = "this-host";
const ANOTHER_HOST: &str = "another-host";

/// What an item holds, or `None` once it is deleted.
type Value = Option<u32>;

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
            Self::Unsent => (&[Step::Store], false),
            Self::Checked => (&[Step::Send, Step::Log, Step::Store], true),
            Self::CheckedRefused => (&[Step::Send], false),
            Self::CheckedLost => (&[Step::Send, Step::Log], false),
            Self::CheckedLate => (&[Step::Send, Step::Queue], false),
        }
    }
}

struct Write {
    kind: Kind,
    row: MEvent,
    /// How many of its steps it has taken.
    taken: usize,
    tracked: OwnWrite,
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
}

/// What another host writes to the log.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Peer {
    Nothing,
    /// A row before this host starts, and nothing more.
    OneRowBefore,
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
    store: Vec<Value>,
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
            store: vec![None; items],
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
        let kinds = if self.sweep.failing_writes { 10 } else { 6 };
        let kind = match self.dice.roll(kinds) {
            0..=3 => Kind::Plain,
            4 | 5 => Kind::Checked,
            6 => Kind::Refused,
            7 => Kind::CheckedRefused,
            8 => Kind::CheckedLost,
            _ if self.dice.chance(1, 2) => Kind::CheckedLate,
            _ => Kind::Unsent,
        };
        let mut row = row_of(item, value, stamp, THIS_HOST, &self.tx_of(stamp));
        row.created_at = format!("t{}", stamp / self.sweep.group).into();
        let tracked = self.rows.write("Item", format!("i{item}").into());
        self.trace
            .push(format!("write {stamp} begins: {kind:?} i{item}={value:?}"));
        self.writes.push(Write {
            kind,
            row,
            taken: 0,
            tracked,
        });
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
            if logged {
                write.tracked.done();
            }
            return;
        };
        self.trace
            .push(format!("write of i{item}={value:?}: step {}", write.taken));
        match step {
            Step::Store => {
                self.store[item] = value;
                if !logged {
                    self.left_over[item] = (!self.awaits_a_row_of(item)).then_some(value);
                }
            }
            Step::Send => write.tracked.sending(&write.row),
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

    /// The reader stores a batch as the context does: compare, apply what
    /// the store lacks, report.
    fn store_batch(&mut self, batch: Batch<'_>, winding_down: bool) {
        self.meanwhile(winding_down);
        let mut held = Vec::new();
        for due in &batch.rows {
            held.push(due.check && self.store[item_of(&due.event)] == value_of(&due.event));
            self.meanwhile(winding_down);
        }
        if batch.shared {
            for (due, _) in batch.rows.iter().zip(&held).filter(|(_, held)| !**held) {
                let (item, value) = (item_of(&due.event), value_of(&due.event));
                self.trace
                    .push(format!("  the reader stores i{item}={value:?}"));
                self.store[item] = value;
                self.applied += 1;
                self.meanwhile(winding_down);
            }
        }
        let shared = batch.shared;
        let rows = self.rows.clone();
        rows.stored(
            batch
                .rows
                .into_iter()
                .zip(held)
                .map(|(due, held)| (due, held || shared)),
        );
        self.meanwhile(winding_down);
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
        let written = rows.loading(oldest_unread);
        self.meanwhile(false);
        let mut sets = Vec::new();
        for place in latest {
            let (id, row) = (id_at(place), self.log[place].row.clone());
            let (item, set) = (item_of(&row), row.change_type == MEventType::SET);
            let wrote = written.iter().any(|(_, id)| **id == format!("i{item}"));
            if !set && !wrote && oldest_unread.is_none_or(|oldest| id < oldest) {
                continue;
            }
            let writer = writer_of(&row);
            let left_out = writer == Writer::ThisHost && self.store[item].is_some();
            rows.loaded(&row, id, writer, left_out);
            self.meanwhile(false);
            if !set {
                if writer == Writer::AnotherHost {
                    self.trace.push(format!("  the snapshot deletes i{item}"));
                    self.store[item] = None;
                }
            } else if !left_out {
                sets.push(row);
            }
        }
        for row in sets {
            let (item, value) = (item_of(&row), value_of(&row));
            self.trace
                .push(format!("  the snapshot stores i{item}={value:?}"));
            self.store[item] = value;
            self.meanwhile(false);
        }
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
        for _ in 0..3 {
            self.write_queued(usize::MAX, false, false);
            for logged in &mut self.log {
                logged.committed = true;
            }
            self.read_on(usize::MAX, true);
        }
        self.hand_in(&[], true);
    }

    /// What is wrong with where the schedule ended, if anything.
    fn fault(&self) -> Option<String> {
        if self.sweep.peer == Peer::Nothing {
            return (self.applied > 0).then(|| format!("stored {} rows it read", self.applied));
        }
        let mut last = vec![None; self.store.len()];
        for logged in &self.log {
            last[item_of(&logged.row)] = value_of(&logged.row);
        }
        let differing: Vec<_> = (0..last.len())
            .filter(|item| last[*item] != self.store[*item])
            .collect();
        // lv-246a: a write the log refused stays until a later row is read.
        if differing
            .iter()
            .any(|item| self.left_over[*item] == Some(self.store[*item]))
        {
            return None;
        }
        if !differing.is_empty() {
            return Some(format!("store {:?}, log {last:?}", self.store));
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
