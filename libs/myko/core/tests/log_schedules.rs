//! Seeded random schedules of writes, commits, reads and restarts over one
//! log, written by a producer like the Postgres one: one queue for each host,
//! rows that commit some time after they are written, and ids that become
//! visible out of order.
//!
//! Intent: hosts that share a log agree with its last row for every item once
//! everything is read, and somebody watching a host that has a log to itself
//! sees just what it wrote.

#![allow(clippy::expect_used)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

pub use myko::*;
use myko::{
    common::to_value::ToValue,
    item::AnyItem,
    prelude::{Eventable, Materialize, Watchable},
    server::{
        CheckedPersistError, EventRecord, HandlerRegistry, LogId, LogRow, LogTail,
        MykoServerContext, MykoServerRuntime, PersistError, Persister, RelationshipManager,
        RevisionGuard, persister::PersisterRouter,
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
use uuid::Uuid;

/// Hyphae's reactive world is process-wide, so the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

const ITEMS: [&str; 3] = ["a", "b", "c"];
const STEPS: usize = 70;

/// `MYKO_LOG_SCHEDULE_SEEDS` sets how many schedules a seeded test runs.
fn seeds() -> u64 {
    std::env::var("MYKO_LOG_SCHEDULE_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(1000)
}

pub mod entry {
    use myko::prelude::*;

    #[myko_item]
    pub struct LsEntry {
        pub value: String,
    }
}

pub mod parent {
    use myko::prelude::*;

    #[myko_item]
    pub struct LsParent {
        pub value: String,
    }
}

pub mod child {
    use myko::prelude::*;

    use super::parent::{LsParent, LsParentId};

    #[myko_item]
    pub struct LsChild {
        #[belongs_to(LsParent)]
        pub parent_id: LsParentId,
        pub value: String,
    }
}

use child::LsChild;
use entry::LsEntry;
use parent::LsParent;

const TYPES: [&str; 3] = [
    LsEntry::ENTITY_NAME_STATIC,
    LsParent::ENTITY_NAME_STATIC,
    LsChild::ENTITY_NAME_STATIC,
];

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Row {
    event: MEvent,
    committed: bool,
}

/// A row's id is its place here, counted from one.
type Log = Arc<Mutex<Vec<Row>>>;

fn id_at(index: usize) -> LogId {
    LogId(u64::try_from(index).expect("a short log").saturating_add(1))
}

/// How the log answers a checked write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Taken,
    Refused,
    /// The log takes the rows, but the answer never arrives.
    Lost,
    /// The caller stops waiting before the log gets the rows, so it never does.
    Dropped,
    /// The caller stops waiting, and the rows are written later.
    Late,
    /// The answer is lost, and the retry meets its own rows and reports a
    /// conflict.
    RefusedButTaken,
}

const ANSWERS: [Answer; 6] = [
    Answer::Taken,
    Answer::Refused,
    Answer::Lost,
    Answer::Dropped,
    Answer::Late,
    Answer::RefusedButTaken,
];

type Meanwhile = Box<dyn FnOnce() + Send>;

/// Queues a write and commits it later, as a producer thread does.
struct Connection {
    log: Log,
    host: Arc<str>,
    queued: Mutex<Vec<MEvent>>,
    answer: Mutex<Answer>,
    refuses: AtomicBool,
    /// Whether this host's rows come back to it at all.
    reads_back: bool,
    /// Happens in the middle of the next write, before or after its row is
    /// handed over.
    before: Mutex<Option<Meanwhile>>,
    after: Mutex<Option<Meanwhile>>,
}

fn happen(meanwhile: &Mutex<Option<Meanwhile>>) {
    let meanwhile = locked(meanwhile).take();
    if let Some(meanwhile) = meanwhile {
        meanwhile();
    }
}

fn failed(entity_type: &Arc<str>) -> PersistError {
    PersistError {
        entity_type: entity_type.clone(),
        message: "refused or timed out".into(),
    }
}

impl Connection {
    /// Write up to `count` queued rows. One connection writes them, so what it
    /// wrote before has committed. `open` leaves these uncommitted behind later
    /// ids, and `twice` writes them again, as a retry after a lost answer.
    fn write_queued(&self, count: usize, open: bool, twice: bool) {
        let rows: Vec<_> = {
            let mut queued = locked(&self.queued);
            let count = count.min(queued.len());
            queued.drain(..count).collect()
        };
        let mut log = locked(&self.log);
        for row in log.iter_mut() {
            row.committed |= row.event.source_id.as_ref() == Some(&self.host);
        }
        let copies = if twice { 2 } else { 1 };
        log.extend((0..copies).flat_map(|_| {
            rows.iter().cloned().map(|event| Row {
                event,
                committed: !open,
            })
        }));
    }
}

impl Persister for Connection {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        happen(&self.before);
        if self.refuses.load(Ordering::SeqCst) {
            return Err(failed(&event.item_type));
        }
        locked(&self.queued).push(event);
        happen(&self.after);
        Ok(())
    }

    fn tails_own_rows(&self) -> bool {
        self.reads_back
    }

    fn persist_checked(
        &self,
        records: Vec<EventRecord>,
        guard: &RevisionGuard,
    ) -> Result<(), CheckedPersistError> {
        happen(&self.before);
        let answer = *locked(&self.answer);
        let events = records.into_iter().map(|record| record.event);
        match answer {
            Answer::Refused => return Err(CheckedPersistError::Conflict { actual: None }),
            Answer::Dropped => {
                return Err(CheckedPersistError::Failed(failed(&guard.entity_type)));
            }
            Answer::Late => {
                locked(&self.queued).extend(events);
                happen(&self.after);
                return Err(CheckedPersistError::Failed(failed(&guard.entity_type)));
            }
            Answer::Taken | Answer::Lost | Answer::RefusedButTaken => {}
        }
        // The producer is one queue: what was queued before goes first.
        locked(&self.queued).extend(events);
        self.write_queued(usize::MAX, false, false);
        happen(&self.after);
        match answer {
            Answer::Lost => Err(CheckedPersistError::Failed(failed(&guard.entity_type))),
            Answer::RefusedButTaken => Err(CheckedPersistError::Conflict { actual: None }),
            _ => Ok(()),
        }
    }
}

/// When a starting process writes, and whether its snapshot has the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Early {
    InTheSnapshot,
    BeforeTheSnapshot,
    WhileItLoads,
}

/// Where a host's reader is in the log.
#[derive(Default)]
struct Place {
    read: usize,
    /// Rows passed over because they had not committed.
    skipped: BTreeSet<usize>,
}

impl Place {
    fn oldest_unread(&self) -> Option<LogId> {
        self.skipped.first().copied().map(id_at)
    }
}

struct Host {
    ctx: MykoServerContext,
    connection: Arc<Connection>,
    reader: Mutex<(LogTail, Place)>,
}

impl Host {
    fn on(log: &Log) -> Arc<Self> {
        Self::reading_back(log, true)
    }

    fn reading_back(log: &Log, reads_back: bool) -> Arc<Self> {
        Self::named(Uuid::new_v4(), log, reads_back)
    }

    fn named(host_id: Uuid, log: &Log, reads_back: bool) -> Arc<Self> {
        let connection = Arc::new(Connection {
            log: log.clone(),
            host: host_id.to_string().into(),
            queued: Mutex::default(),
            answer: Mutex::new(Answer::Taken),
            refuses: AtomicBool::new(false),
            reads_back,
            before: Mutex::default(),
            after: Mutex::default(),
        });
        let mut router = PersisterRouter::default();
        router.set_default(Some(connection.clone()));
        let ctx = MykoServerContext::new(
            host_id,
            Arc::new(StoreRegistry::new()),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(router),
            Arc::new(myko::search::SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        );
        let reader = Mutex::new((ctx.log_tail(), Place::default()));
        Arc::new(Self {
            ctx,
            connection,
            reader,
        })
    }

    /// A new process on the same log: it loads the latest row of every item
    /// and reads on from there. `commits_first` tells whether the rows the old
    /// process left uncommitted commit before the snapshot or after it, and
    /// `same_id` whether the new process keeps the old one's host id. The new
    /// process may write `early`, before its snapshot is stored.
    #[allow(clippy::significant_drop_tightening)] // one reader reads at a time
    fn restarted(
        old: &Self,
        commits_first: bool,
        same_id: bool,
        early: Option<(Early, Arc<dyn AnyItem>)>,
    ) -> Arc<Self> {
        let log = &old.connection.log;
        let old_id = old.ctx.host_id.to_string();
        let commit = || {
            for row in locked(log).iter_mut() {
                row.committed |= row.event.source_id.as_deref() == Some(old_id.as_str());
            }
        };
        if commits_first {
            commit();
        }
        let host_id = if same_id {
            old.ctx.host_id
        } else {
            Uuid::new_v4()
        };
        let new = Self::named(host_id, log, true);
        let (when, early) = early.unzip();
        let write = || {
            let item = early.clone().expect("an early write");
            new.ctx.set_dyn(item).expect("early write");
        };
        match when {
            Some(Early::InTheSnapshot) => {
                write();
                new.connection.write_queued(usize::MAX, false, false);
            }
            Some(Early::BeforeTheSnapshot) => write(),
            Some(Early::WhileItLoads) | None => {}
        }
        {
            let mut reader = locked(&new.reader);
            let (tail, place) = &mut *reader;
            let log = locked(log);
            let mut latest = BTreeMap::new();
            for (index, row) in log.iter().enumerate() {
                if row.committed {
                    let id = row.event.item.get("id").and_then(|id| id.as_str());
                    latest.insert((row.event.item_type.clone(), id.map(str::to_owned)), index);
                } else {
                    place.skipped.insert(index);
                }
            }
            place.read = log.len();
            let oldest_unread = place.oldest_unread();
            let mut latest: Vec<_> = latest.into_values().collect();
            latest.sort_unstable();
            let mut load = tail.load(oldest_unread);
            if when == Some(Early::WhileItLoads) {
                write();
            }
            let written = load.written().to_vec();
            // A backend says which rows the host still awaits are in the
            // snapshot.
            let sent = load.sent().to_vec();
            for row in log.iter().filter(|row| row.committed) {
                if sent.contains(&row.event.tx) {
                    load.in_snapshot(&row.event);
                }
            }
            for index in latest {
                let row = log.get(index).expect("in the log");
                let id = row.event.item.get("id").and_then(|id| id.as_str());
                // A backend leaves out a delete that no late row can precede
                // and that follows no write of this process.
                if row.event.change_type == MEventType::SET
                    || oldest_unread.is_some_and(|oldest| id_at(index) > oldest)
                    || written.iter().any(|(item_type, item_id)| {
                        *item_type == row.event.item_type && Some(&**item_id) == id
                    })
                {
                    load.push_at(id_at(index), &row.event);
                }
            }
            load.finish().expect("load");
        }
        commit();
        new
    }

    fn id(&self) -> String {
        self.ctx.host_id.to_string()
    }

    fn write_checked(&self, items: Vec<Arc<dyn AnyItem>>, answer: Answer) {
        *locked(&self.connection.answer) = answer;
        let first = items.first().expect("an item");
        let guard = RevisionGuard {
            entity_type: first.entity_type().into(),
            item_id: first.id(),
            expected: None,
        };
        let result = self.ctx.replace_batch_any_checked(items, [], &guard);
        assert_eq!(result.is_ok(), answer == Answer::Taken, "{answer:?}");
    }

    /// One pass of a reader: with `recheck`, the rows passed over that
    /// committed since, then up to `count` rows further on, never part of a
    /// change.
    #[allow(clippy::significant_drop_tightening)] // one reader reads at a time
    fn read(&self, count: usize, recheck: bool) {
        let mut reader = locked(&self.reader);
        let (tail, place) = &mut *reader;
        let mut late = Vec::new();
        let mut next = Vec::new();
        {
            let log = locked(&self.connection.log);
            let row = |index: usize, row: &Row| LogRow {
                id: id_at(index),
                event: row.event.clone(),
            };
            if recheck {
                place.skipped.retain(|&index| {
                    let Some(found) = log.get(index).filter(|row| row.committed) else {
                        return true;
                    };
                    late.push(row(index, found));
                    false
                });
            }
            let mut last_tx: Option<Arc<str>> = None;
            for (taken, (index, found)) in log.iter().enumerate().skip(place.read).enumerate() {
                if taken >= count && last_tx.as_ref() != Some(&found.event.tx) {
                    break;
                }
                if found.committed {
                    next.push(row(index, found));
                } else {
                    place.skipped.insert(index);
                }
                last_tx = Some(found.event.tx.clone());
                place.read = index.saturating_add(1);
            }
        }
        let oldest_unread = place.oldest_unread();
        tail.read(&late, oldest_unread);
        tail.read(&next, oldest_unread);
    }

    /// Have `meanwhile` happen in the middle of this host's next write.
    fn in_next_write(&self, after: bool, meanwhile: Meanwhile) {
        let connection = &self.connection;
        let when = if after {
            &connection.after
        } else {
            &connection.before
        };
        *locked(when) = Some(meanwhile);
    }

    fn forget_next_write(&self) {
        *locked(&self.connection.before) = None;
        *locked(&self.connection.after) = None;
    }

    /// Every state somebody watching this host sees from here on.
    fn watch(&self) -> (Arc<Mutex<Vec<String>>>, impl Drop + use<>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let guards: Vec<_> = TYPES
            .iter()
            .map(|entity_type| {
                let store = self.ctx.registry.get_or_create(entity_type);
                let seen = seen.clone();
                store.entries().materialize().subscribe(move |signal| {
                    if let hyphae::Signal::Value(rows) = signal {
                        let mut held: Vec<_> = rows
                            .iter()
                            .map(|(id, item)| format!("{id}={:?}", value_in(&item.to_value())))
                            .collect();
                        held.sort();
                        locked(&seen).push(format!("{entity_type}: {}", held.join(" ")));
                    }
                })
            })
            .collect();
        (seen, guards)
    }

    fn values(&self) -> BTreeMap<String, String> {
        let mut values = BTreeMap::new();
        for entity_type in TYPES {
            let store = self.ctx.registry.get_or_create(entity_type);
            for (id, item) in &store.snapshot() {
                if let Some(value) = value_in(&item.to_value()) {
                    values.insert(format!("{entity_type}:{id}"), value);
                }
            }
        }
        values
    }
}

fn value_in(item: &serde_json::Value) -> Option<String> {
    item.get("value")
        .and_then(|value| value.as_str().map(str::to_owned))
}

fn entry(id: &str, value: &str) -> Arc<dyn AnyItem> {
    Arc::new(LsEntry {
        id: id.into(),
        value: value.into(),
    })
}

/// The items the committed log ends on, without the deleted ones.
fn last_in_log(log: &Log) -> BTreeMap<String, String> {
    let mut last = BTreeMap::new();
    for row in locked(log).iter().filter(|row| row.committed) {
        let id = row.event.item.get("id").and_then(|id| id.as_str());
        let Some(id) = id else { continue };
        let key = format!("{}:{id}", row.event.item_type);
        match (row.event.change_type, value_in(&row.event.item)) {
            (MEventType::SET, Some(value)) => {
                last.insert(key, value);
            }
            _ => {
                last.remove(&key);
            }
        }
    }
    last
}

/// Xorshift, so that a seed always names the same steps. Where a step runs a
/// second thread, the threads may still meet differently from run to run.
struct Dice(u64);

impl Dice {
    const fn seeded(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let sides = u64::try_from(sides).expect("few sides");
        let rolled = self.0.checked_rem(sides).expect("a die has sides");
        usize::try_from(rolled).expect("below sides")
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        *from.get(self.roll(from.len())).expect("in range")
    }
}

/// Threads a write was still blocking when its step ended.
static WAITING: Mutex<Vec<thread::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Run `task` on another thread, as a reader or a second writer does. The
/// write it happens in may block it, so it is joined once the write is done.
fn beside(task: impl FnOnce() + Send + 'static) {
    let (done, wait) = flume::bounded::<()>(1);
    let handle = thread::spawn(move || {
        task();
        done.send(()).ok();
    });
    if wait.recv_timeout(Duration::from_millis(100)).is_ok() {
        handle.join().expect("thread");
    } else {
        locked(&WAITING).push(handle);
    }
}

fn join_waiting() {
    let handles: Vec<_> = locked(&WAITING).drain(..).collect();
    for handle in handles {
        handle.join().expect("thread");
    }
}

/// A parent or a child is written or deleted, so that deletes cascade.
fn family_step(dice: &mut Dice, host: &Host, id: &str, value: &str) -> String {
    let parent = LsParent {
        id: id.into(),
        value: value.into(),
    };
    match dice.roll(3) {
        0 => {
            host.ctx.set(&parent).expect("parent");
            format!("set parent {id}={value}")
        }
        1 => {
            host.ctx.del(&parent).expect("delete parent");
            format!("delete parent {id}")
        }
        _ => {
            let of = dice.pick(&ITEMS);
            let child = LsChild {
                id: id.into(),
                parent_id: of.into(),
                value: value.into(),
            };
            let stored = host.ctx.set(&child).is_ok();
            format!("set child {id} of {of}={value} stored={stored}")
        }
    }
}

/// One change of up to three items.
fn change_step(dice: &mut Dice, host: &Host, id: &str, value: &str) -> String {
    let other = dice.pick(&ITEMS);
    let third = dice.pick(&ITEMS);
    let mut upserts = vec![entry(id, value)];
    if other != id {
        upserts.push(entry(other, value));
    }
    let gone = if third != id && third != other && dice.roll(2) == 0 {
        vec![entry(third, value)]
    } else {
        Vec::new()
    };
    let count = gone.len();
    host.ctx.replace_batch_any(upserts, gone).expect("change");
    format!("change {id},{other}={value} deletes {count} ({third})")
}

/// Another host whose queued rows commit in the middle of a step, or none.
fn feeder(dice: &mut Dice, hosts: &[Arc<Host>], alone: bool) -> Option<Arc<Host>> {
    (!alone && dice.roll(2) == 0).then(|| hosts.get(dice.roll(hosts.len())).expect("host").clone())
}

/// A reader runs in the middle of this host's next write, once another host's
/// rows and this host's earlier ones have committed.
fn read_in_next_write(
    dice: &mut Dice,
    hosts: &[Arc<Host>],
    host: &Arc<Host>,
    alone: bool,
) -> String {
    let feeder = feeder(dice, hosts, alone);
    let (after, own, recheck) = (dice.roll(2) == 0, dice.roll(2) == 0, dice.roll(2) == 0);
    let reader = host.clone();
    host.in_next_write(
        after,
        Box::new(move || {
            if let Some(feeder) = &feeder {
                feeder.connection.write_queued(usize::MAX, false, false);
            }
            if own {
                reader.connection.write_queued(usize::MAX, false, false);
            }
            beside(move || reader.read(usize::MAX, recheck));
        }),
    );
    format!("read in the next write, after={after} own={own} recheck={recheck}")
}

/// Two threads of this host write one item, the second whole inside the
/// first, so that the store and the log end on different ones. Another host's
/// row may commit between their rows.
fn two_writers(
    dice: &mut Dice,
    hosts: &[Arc<Host>],
    host: &Arc<Host>,
    (id, value): (&str, &str),
    alone: bool,
) -> String {
    let feeder = feeder(dice, hosts, alone);
    let (open, fed) = (dice.roll(3) == 0, feeder.is_some());
    let (after, checked) = (dice.roll(2) == 0, dice.roll(3) == 0);
    let (writer, inner) = (host.clone(), entry(id, &format!("{value}x")));
    host.in_next_write(
        after,
        Box::new(move || {
            let second = writer.clone();
            beside(move || second.ctx.set_dyn(inner).expect("second writer"));
            if let Some(feeder) = &feeder {
                writer.connection.write_queued(usize::MAX, open, false);
                feeder.connection.write_queued(usize::MAX, false, false);
            }
        }),
    );
    if checked {
        host.write_checked(vec![entry(id, value)], Answer::Taken);
    } else {
        host.ctx.set_dyn(entry(id, value)).expect("first writer");
    }
    format!(
        "two writers {id}={value}, {value}x after={after} checked={checked} fed={fed} open={open}"
    )
}

/// Run one step on host `h` and say what it was. `alone` leaves out what only
/// hosts that share a log can do, and adds writes the log never gets.
fn step(dice: &mut Dice, hosts: &mut [Arc<Host>], h: usize, value: &str, alone: bool) -> String {
    let host = hosts.get(h).expect("host").clone();
    let id = dice.pick(&ITEMS);
    let done = match dice.roll(26) {
        0..=2 => {
            host.ctx.set_dyn(entry(id, value)).expect("set");
            format!("set {id}={value}")
        }
        3 => {
            host.ctx.del_dyn(entry(id, value)).expect("delete");
            format!("delete {id}")
        }
        4 => family_step(dice, &host, id, value),
        5 => change_step(dice, &host, id, value),
        6 | 7 => {
            let answer = dice.pick(&ANSWERS);
            let other = dice.pick(&ITEMS);
            let mut items = vec![entry(id, value)];
            if other != id && dice.roll(2) == 0 {
                items.push(entry(other, value));
            }
            let count = items.len();
            host.write_checked(items, answer);
            format!("checked {id} (+{other}: {count})={value} {answer:?}")
        }
        8..=10 => {
            let count = dice.pick(&[1, 2, 3]);
            let (open, twice) = (dice.roll(3) == 0, dice.roll(5) == 0);
            host.connection.write_queued(count, open, twice);
            format!("log {count} open={open} twice={twice}")
        }
        11 | 12 => {
            let count = dice.pick(&[1, 2, 3, 4]);
            host.read(count, false);
            format!("read on {count}, no recheck")
        }
        13 | 14 => read_in_next_write(dice, hosts, &host, alone),
        15 | 16 => two_writers(dice, hosts, &host, (id, value), alone),
        17 if !alone => {
            let (commits_first, same_id) = (dice.roll(2) == 0, dice.roll(2) == 0);
            let when = dice.pick(&[
                None,
                Some(Early::InTheSnapshot),
                Some(Early::BeforeTheSnapshot),
                Some(Early::WhileItLoads),
            ]);
            let early = when.map(|when| (when, entry(id, value)));
            let new = Host::restarted(&host, commits_first, same_id, early);
            *hosts.get_mut(h).expect("host") = new;
            format!("restart, commits_first={commits_first} same_id={same_id} writes {id} {when:?}")
        }
        17 | 18 if alone => {
            host.connection.refuses.store(true, Ordering::SeqCst);
            let result = host.ctx.set_dyn(entry(id, value));
            host.connection.refuses.store(false, Ordering::SeqCst);
            assert!(result.is_err());
            format!("refused {id}={value}")
        }
        18 => {
            // A refused write stays in the store until a row of its item is
            // read, so each item gets a row first, which nothing reads yet.
            let other = dice.pick(&ITEMS);
            let again = format!("{value}r");
            host.forget_next_write();
            for item in [other, id] {
                host.ctx.set_dyn(entry(item, value)).expect("set");
            }
            host.connection.refuses.store(true, Ordering::SeqCst);
            let result = host
                .ctx
                .set_batch_any([entry(other, &again), entry(id, &again)]);
            host.connection.refuses.store(false, Ordering::SeqCst);
            assert!(result.is_err());
            format!("set {other},{id}={value}, refused change to {again}")
        }
        19 if alone => {
            let live = LsEntry {
                id: id.into(),
                value: value.into(),
            };
            host.ctx.set_transient(&live).expect("live");
            format!("live-only {id}={value}")
        }
        _ => {
            let count = dice.pick(&[1, 2, 3, 4]);
            host.read(count, true);
            format!("read {count}")
        }
    };
    join_waiting();
    done
}

/// Commit and read everything. Rows applied from the log can cascade into new
/// rows, so it takes a few rounds.
fn finish(hosts: &[Arc<Host>]) {
    for host in hosts {
        host.forget_next_write();
    }
    for _ in 0..4 {
        for host in hosts {
            host.connection.write_queued(usize::MAX, false, false);
        }
        for host in hosts {
            host.read(usize::MAX, true);
            host.read(0, true);
        }
    }
}

#[test]
fn hosts_sharing_a_log_agree_with_it_once_everything_is_read() {
    let _serial = locked(&SERIAL);
    let mut wrong = Vec::new();
    for seed in 0..seeds() {
        let mut dice = Dice::seeded(seed);
        let log = Log::default();
        let mut hosts = vec![Host::on(&log), Host::on(&log), Host::on(&log)];
        let mut steps = Vec::new();
        for n in 0..STEPS {
            let h = dice.roll(hosts.len());
            let done = step(&mut dice, &mut hosts, h, &format!("h{h}s{n}"), false);
            steps.push(format!("{h}: {done}"));
        }
        // A host restarted late may have read no other host's row since, and
        // such a host applies nothing. This one writes a row for each to read.
        let witness = Host::on(&log);
        witness.ctx.set_dyn(entry("witness", "w")).expect("set");
        hosts.push(witness);
        finish(&hosts);
        let last = last_in_log(&log);
        for (h, host) in hosts.iter().enumerate() {
            let held = host.values();
            if held != last {
                wrong.push(format!(
                    "seed {seed}, host {h} ({}): {held:?}, log {last:?}: {steps:#?}",
                    host.id()
                ));
                break;
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "hosts differ from the log in {} of {} schedules, first {}",
        wrong.len(),
        seeds(),
        wrong.first().map_or("", String::as_str)
    );
}

/// The other host runs the same schedule and never hears of its own rows.
#[test]
fn reading_a_log_nobody_else_writes_shows_a_watcher_nothing() {
    let _serial = locked(&SERIAL);
    for seed in 0..seeds() {
        let [(steps, seen), (_, expected)] = [true, false].map(|reads_back| {
            let mut dice = Dice::seeded(seed);
            let mut hosts = vec![Host::reading_back(&Log::default(), reads_back)];
            let (seen, _watching) = hosts.first().expect("host").watch();
            let steps: Vec<_> = (0..STEPS)
                .map(|n| step(&mut dice, &mut hosts, 0, &format!("s{n}"), true))
                .collect();
            finish(&hosts);
            let seen = locked(&seen).clone();
            (steps, seen)
        });
        assert_eq!(seen, expected, "seed {seed}: {steps:#?}");
    }
}

/// A host reads its rows back in the order it wrote them, so an earlier one is
/// never what the log ends on.
#[test]
fn a_host_that_shares_its_log_does_not_step_back_to_a_row_it_wrote_earlier() {
    let _serial = locked(&SERIAL);
    let log = Log::default();
    let host = sharing(&log);
    let (seen, _watching) = host.watch();
    let before = locked(&seen).len();

    host.ctx.set_dyn(entry("a", "first")).expect("set");
    host.ctx.set_dyn(entry("a", "second")).expect("set");
    for _ in 0..2 {
        host.connection.write_queued(1, false, false);
        host.read(usize::MAX, true);
    }

    let seen: Vec<_> = locked(&seen).iter().skip(before).cloned().collect();
    let state = |a: &str| format!("LsEntry: a=Some({a:?}) b=Some(\"theirs\")");
    assert_eq!(seen, [state("first"), state("second")]);
}

/// A host that has read another host's row.
fn sharing(log: &Log) -> Arc<Host> {
    let (host, other) = (Host::on(log), Host::on(log));
    other.ctx.set_dyn(entry("b", "theirs")).expect("set");
    other.connection.write_queued(usize::MAX, false, false);
    host.read(usize::MAX, true);
    host
}

/// The log refuses a change at its first row, so the second row is in the
/// store and was never sent.
#[test]
fn a_row_the_log_was_never_sent_does_not_outlast_the_items_last_row() {
    let _serial = locked(&SERIAL);
    let log = Log::default();
    let host = sharing(&log);
    host.ctx.set_dyn(entry("a", "first")).expect("set");
    host.connection.refuses.store(true, Ordering::SeqCst);
    let refused = host
        .ctx
        .set_batch_any([entry("c", "second"), entry("a", "second")]);
    host.connection.refuses.store(false, Ordering::SeqCst);
    assert!(refused.is_err());

    finish(std::slice::from_ref(&host));
    assert_eq!(
        host.values().get("LsEntry:a"),
        last_in_log(&log).get("LsEntry:a")
    );
}

/// One change holds another host's row and then this host's, and is read
/// while this host's write still runs.
#[test]
fn a_change_read_while_its_write_runs_ends_on_its_last_row() {
    let _serial = locked(&SERIAL);
    let log = Log::default();
    let host = sharing(&log);
    let reader = host.clone();
    host.in_next_write(
        true,
        Box::new(move || {
            {
                let mut log = locked(&reader.connection.log);
                let own = log.pop().expect("the write's row");
                let mut theirs = MEvent::set_from_value(
                    LsEntry::ENTITY_NAME_STATIC,
                    entry("a", "theirs").to_value(),
                    "another",
                );
                theirs.tx = own.event.tx.clone();
                log.push(Row {
                    event: theirs,
                    committed: true,
                });
                log.push(own);
            }
            beside(move || reader.read(usize::MAX, true));
        }),
    );
    host.write_checked(vec![entry("a", "ours")], Answer::Taken);
    join_waiting();

    finish(std::slice::from_ref(&host));
    assert_eq!(host.values(), last_in_log(&log));
}
