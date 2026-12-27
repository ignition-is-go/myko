//! Rows that live in a partition, written by many threads at once.
//!
//! A write that comes with a shared row reaches the memory of the partition
//! later than the store. The rule is the same as for every row: the store has
//! the writes of a row in the order in which memory has them, so a start shows
//! each row as memory had it.
//!
//! The race is short in a normal run. `MYKO_NODE_STORE_RACE_ROUNDS` and
//! `MYKO_NODE_STORE_RACE_SEED` make it longer or another one.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::too_many_lines
)]

mod common;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use common::{
    faults::Draws,
    held::{self, Control, LIMIT, Release, spawn},
    user::command,
};
use home::Home;
use myko::{
    command::CommandHandler as _,
    entities::undo::UndoTransaction,
    hyphae::MapDiff,
    item::AnyItem,
    prelude::*,
    saga::{CausedSagaCommand, SagaCommand as _},
    server::{MykoServerContext, PartitionKey, PartitionSchema, PersistError},
    wire::{MEvent, MEventType},
};
use myko_entry::{Content, Delivery, Edit, Opened, Sequence, Subject};
use myko_journal::Journal as _;
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use piece::{Piece, PieceId};
use reading::{Reading, ReadingId};
use room::Room;
use sample::{Sample, SampleId};
use steps::PutReading;
use tag::Tag;

mod room {
    use myko::prelude::*;

    /// Shared. Setting one opens the partition named by its id.
    #[myko_item]
    pub struct Room {}
}

mod tag {
    use myko::prelude::*;

    /// Shared.
    #[myko_item]
    pub struct Tag {
        pub n: i64,
    }
}

mod reading {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Lives in the room that it names.
    #[myko_item]
    pub struct Reading {
        #[myko_partition_key]
        pub room: Arc<str>,
        pub n: i64,
    }
}

mod piece {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::tag::{Tag, TagId};

    /// Lives in a room, and goes with the shared row that it belongs to.
    #[myko_item]
    pub struct Piece {
        #[myko_partition_key]
        pub room: Arc<str>,
        #[belongs_to(Tag)]
        pub tag_id: TagId,
        pub n: i64,
    }
}

mod home {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Shared. Says in which room the sample of the same id lives.
    #[myko_item]
    pub struct Home {
        pub room: Arc<str>,
    }
}

mod sample {
    use myko::prelude::*;

    /// Lives where the [`Home`](super::home::Home) of its id says.
    #[myko_item]
    pub struct Sample {
        pub n: i64,
    }
}

mod steps {
    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        prelude::*,
    };

    use super::reading::Reading;

    /// What a saga does because of a shared row.
    #[myko_command]
    pub struct PutReading {
        pub reading: String,
        pub n: i64,
    }

    impl CommandHandler for PutReading {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.emit_set(&Reading {
                room: "r".into(),
                n: self.n,
                id: self.reading.as_str().into(),
            })
        }
    }
}

fn number(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |set| set.parse().unwrap())
}

/// Runs a race, and fails when it does not end: a thread that failed leaves
/// the others waiting for it.
fn ends(work: fn(u64), rounds: u64) {
    let limit = LIMIT + Duration::from_millis(500) * u32::try_from(rounds).unwrap();
    spawn(move || work(rounds))
        .recv_timeout(limit)
        .expect("the race failed or did not end");
}

fn schema() -> PartitionSchema {
    PartitionSchema::new().lifecycle::<Room>().route::<Sample>(
        &[Home::ENTITY_NAME_STATIC],
        |root, sample| {
            let homes = root.registry.get(Home::ENTITY_NAME_STATIC)?;
            let home = homes.get_value(&sample.id())?;
            let home = AnyItem::as_any(home.as_ref()).downcast_ref::<Home>()?;
            Some(PartitionKey::new(home.room.clone()))
        },
    )
}

fn serve(store: &Arc<NodeStore>) -> (MykoServer, Arc<MykoServerContext>) {
    let started = MykoServer::builder()
        .with_store(store.clone())
        .with_partitions(schema())
        .build();
    started.load_store().unwrap();
    let server = Arc::new(started.ctx());
    (started, server)
}

fn arc(item: impl AnyItem) -> Arc<dyn AnyItem> {
    Arc::new(item)
}

fn reading(room: &str, id: &str, n: i64) -> Reading {
    Reading {
        room: room.into(),
        n,
        id: id.into(),
    }
}

fn tag(id: &str, n: i64) -> Tag {
    Tag { id: id.into(), n }
}

const ROWS: [&str; 3] = ["a", "b", "c"];
const SAMPLES: [&str; 2] = ["one", "two"];
/// `r` and `q` stay open. `s` opens and closes while others write to it.
const ROOMS: [&str; 3] = ["r", "q", "s"];

type Rows = BTreeMap<String, i64>;

/// Every row in a partition that is open, as memory shows it.
fn shown(server: &MykoServerContext) -> Rows {
    server.settle();
    let mut all = Rows::new();
    for name in ROOMS {
        let Some(room) = server.partition(&PartitionKey::new(name)) else {
            continue;
        };
        for id in ROWS {
            let id = format!("{name}{id}");
            if let Some(row) = room.entity_snapshot::<Reading>(&ReadingId::from(id.as_str())) {
                all.insert(format!("Reading {id}"), row.n);
            }
            if let Some(row) = room.entity_snapshot::<Piece>(&PieceId::from(id.as_str())) {
                all.insert(format!("Piece {id}"), row.n);
            }
        }
        for id in SAMPLES {
            if let Some(row) = room.entity_snapshot::<Sample>(&SampleId::from(id)) {
                let twice = all.insert(format!("Sample {id}"), row.n);
                assert_eq!(twice, None, "{id} is in two rooms");
            }
        }
    }
    all
}

/// Every change of a row on the disk that sets `n` or removes the row, up to
/// the entry `end`.
fn changes(control: &Control, end: usize) -> Vec<(String, Option<i64>)> {
    let journal = control.records();
    let chain = journal.chains().unwrap()[0];
    let mut changes = Vec::new();
    let mut at = Some(Sequence::FIRST);
    while let Some(number) = at.filter(|at| usize::try_from(at.get()).unwrap() <= end) {
        let records = journal.at(&chain, number).unwrap();
        let Some(record) = records.first() else {
            break;
        };
        if let Delivery::Full(entry) = record.delivery()
            && let Opened::Content(Content::Change(change)) = entry.open().unwrap()
            && let Subject::Entity(id) = &change.subject
        {
            let row = format!("{} {id}", change.ty.name);
            match &change.edit {
                Edit::Remove(_) => changes.push((row, None)),
                Edit::Fields(fields) => {
                    let set = fields.edits().iter().find(|edit| &*edit.field == "n");
                    if let Some(value) = set.and_then(|edit| edit.value.as_ref()) {
                        let n = serde_json::from_slice(value.as_bytes()).unwrap();
                        changes.push((row, Some(n)));
                    }
                }
            }
        }
        at = number.next();
    }
    changes
}

/// What the memory of a room had, value for value, by row.
type Seen = Arc<Mutex<BTreeMap<String, Vec<Option<i64>>>>>;

/// Notes each value of a reading that `room` shows. It listens while the
/// guard is kept.
fn watch(room: &MykoServerContext) -> (Seen, impl Sized) {
    fn note(seen: &Seen, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        let push = |id: &Arc<str>, row: Option<&Arc<dyn AnyItem>>| {
            let n = row.map(|row| {
                let row = AnyItem::as_any(row.as_ref()).downcast_ref::<Reading>();
                row.unwrap().n
            });
            let row = format!("Reading {id}");
            seen.lock().unwrap().entry(row).or_default().push(n);
        };
        match diff {
            MapDiff::Initial { .. } => {}
            MapDiff::Insert { key, value } => push(key, Some(value)),
            MapDiff::Update { key, new_value, .. } => push(key, Some(new_value)),
            MapDiff::Remove { key, .. } => push(key, None),
            MapDiff::Batch { changes } => changes.iter().for_each(|diff| note(seen, diff)),
        }
    }
    let seen = Seen::default();
    let noted = Arc::clone(&seen);
    let store = room.registry.get_or_create(Reading::ENTITY_NAME_STATIC);
    let guard = room.in_domain(|| store.subscribe_diffs(move |diff| note(&noted, diff)));
    (seen, guard)
}

/// The ways in which a thread writes.
const KINDS: u64 = 16;

struct Write<'a> {
    server: &'a Arc<MykoServerContext>,
    /// A row, and a number that no other write has.
    id: &'a str,
    n: i64,
    tx: &'a str,
    /// The transaction of an earlier write.
    earlier: String,
    /// One of the thread's own.
    tag: Tag,
    draws: &'a Draws,
}

impl Write<'_> {
    fn is_heads(&self) -> bool {
        self.draws.below(2) == 0
    }

    fn make(&self, kind: u64) -> Result<(), String> {
        let (server, n) = (self.server, self.n);
        let told = |error: PersistError| error.to_string();
        let of = |room: &str| format!("{room}{}", self.id);
        let row = reading("r", &of("r"), n);
        match kind {
            // At once.
            0 => server.set(&row).map_err(told),
            1 => server.set_batch_any([arc(row)]).map_err(told),
            // Behind a shared row of the same call.
            2 | 3 => server
                .set_batch_any([arc(self.tag.clone()), arc(row)])
                .map_err(told),
            4 => {
                let (done, unstored) =
                    server.operate(|| server.set_batch_any([arc(self.tag.clone()), arc(row)]));
                unstored.wait().unwrap();
                done.map_err(told)
            }
            // Removals.
            5 => {
                let event = MEvent::from_item(&row, MEventType::DEL, "device");
                server.apply_event(event).map(drop).map_err(told)
            }
            6 => {
                let room = server.partition(&PartitionKey::new("r")).unwrap();
                room.del_by_id(Reading::ENTITY_NAME_STATIC, &of("r"))
                    .map_err(told)
            }
            7 => server
                .del_batch_any([arc(self.tag.clone()), arc(row)])
                .map_err(told),
            // A command, and one that writes the row twice.
            8 => {
                let ctx = command(server, "ann", self.tx);
                let (done, unstored) = server.operate(|| {
                    let twice = self.is_heads();
                    let first = if twice {
                        ctx.emit_set(&reading("r", &of("r"), -n))
                    } else {
                        Ok(())
                    };
                    let done = first.and_then(|()| ctx.emit_set(&row));
                    drop(ctx);
                    done
                });
                unstored.when_stored(drop);
                done.map_err(|error| format!("{error:?}"))
            }
            // A saga that a shared row sets off.
            9 => {
                server.set(&self.tag).map_err(told)?;
                let step = PutReading {
                    reading: of("r"),
                    n,
                };
                let (server, tx) = (Arc::clone(server), self.tx.to_owned());
                let done = spawn(move || {
                    let (done, _) = server.operate(|| {
                        let ctx = command(&server, "saga", &format!("{tx}-saga"));
                        let caused = CausedSagaCommand::new(step, tx.as_str().into());
                        Box::new(caused).execute_boxed(ctx)
                    });
                    done.map_err(|error| format!("{error:?}"))
                });
                done.recv_timeout(LIMIT).unwrap()
            }
            // A room that opens or closes, and a write to it.
            10 => {
                let room = Room { id: "s".into() };
                let done = if self.is_heads() {
                    server.set(&room)
                } else {
                    server.del(&room)
                };
                done.map_err(told)
            }
            11 => {
                let row = arc(reading("s", &of("s"), n));
                let rows = if self.is_heads() {
                    vec![arc(self.tag.clone()), row]
                } else {
                    vec![row]
                };
                // The room can be closed.
                drop(server.set_batch_any(rows));
                Ok(())
            }
            // A sample, and the shared row that moves it.
            12 => {
                let id = SAMPLES[usize::try_from(self.draws.below(2)).unwrap()];
                if self.is_heads() {
                    let room = ROOMS[usize::try_from(self.draws.below(2)).unwrap()];
                    let home = Home {
                        id: id.into(),
                        room: room.into(),
                    };
                    server.set(&home).map_err(told)
                } else {
                    let sample = Sample { id: id.into(), n };
                    server.set(&sample).map_err(told)
                }
            }
            // Pieces, and the shared row that they go with.
            13 => {
                let whole = tag("whole", n);
                let piece = Piece {
                    room: "r".into(),
                    tag_id: "whole".into(),
                    n,
                    id: of("r").as_str().into(),
                };
                let done = match self.draws.below(3) {
                    0 => server.del(&whole),
                    1 => server.set_batch_any([arc(whole), arc(piece)]),
                    _ => server.set(&piece),
                };
                done.map_err(told)
            }
            // An undo, which can be refused.
            14 => {
                let undo = UndoTransaction {
                    transaction_id: self.earlier.clone(),
                };
                let (_refused, unstored) =
                    server.operate(|| undo.execute(command(server, "ann", self.tx)));
                unstored.when_stored(drop);
                Ok(())
            }
            // A shared row of another node.
            _ => {
                let event = MEvent::from_item(&tag("of a peer", n), MEventType::SET, "peer");
                let shown = server.peer_rows().show(&[event], |_, _| false);
                shown.map(drop).map_err(told)
            }
        }
    }
}

/// Whether `part` is in `whole`, in the same order.
fn is_in_order(part: &[Option<i64>], whole: &[Option<i64>]) -> bool {
    let mut whole = whole.iter();
    part.iter().all(|value| whole.any(|other| other == value))
}

fn options(round: u64) -> StoreOptions {
    StoreOptions {
        retry_delay: Duration::from_millis(5),
        flush_limit: Some(Duration::from_secs(60)),
        gap: Duration::from_millis([0, 5, 1][usize::try_from(round % 3).unwrap()]),
        ..StoreOptions::default()
    }
}

/// A crash at the entry `end` leaves each reading as the disk had it there.
fn restarts_at(control: &Control, path: &Path, end: usize, round: u64) {
    let (control, folder) = held::cut(control, path, end, &format!("partition-order-cut-{round}"));
    let mut last = BTreeMap::new();
    for (row, n) in changes(&control, end) {
        if row.starts_with("Reading r") {
            last.insert(row, n);
        }
    }
    let store = held::open_again(&control, &folder, options(round));
    let (started, server) = serve(&store);
    let mut memory = shown(&server);
    memory.retain(|row, _| row.starts_with("Reading r"));
    let disk: Rows = last
        .into_iter()
        .filter_map(|(row, n)| Some((row, n?)))
        .collect();
    assert_eq!(memory, disk, "round {round}, a crash at {end}");
    drop((started, server));
    held::close(store, &folder);
}

#[test]
fn a_start_shows_the_rows_of_a_partition_as_memory_had_them() {
    ends(race, number("MYKO_NODE_STORE_RACE_ROUNDS", 40));
}

fn race(rounds: u64) {
    let seed = number("MYKO_NODE_STORE_RACE_SEED", 0x5eed_0f0f);
    let mut wrong = Vec::new();
    for round in 0..rounds {
        let options = options(round);
        let (store, control, path) = held::open(&format!("partition-order-{round}"), options);
        let (started, server) = serve(&store);
        for name in ["r", "q"] {
            server.set(&Room { id: name.into() }).unwrap();
        }
        server.set(&tag("whole", 0)).unwrap();
        let begun = control.committed();
        let room = server.partition(&PartitionKey::new("r")).unwrap();
        room.settle();
        let (values, watching) = watch(&room);
        // Every second round has only two ways to write, which meet more.
        let draws = Draws::new(seed ^ (round << 16));
        let kinds: Vec<u64> = if round % 2 == 0 {
            (0..KINDS).collect()
        } else {
            vec![2, draws.below(KINDS)]
        };
        let (next, meet) = (AtomicU64::new(1), Barrier::new(4));
        std::thread::scope(|scope| {
            for thread in 0..4_u64 {
                let (server, next, meet, kinds) = (&server, &next, &meet, &kinds);
                scope.spawn(move || {
                    let draws = Draws::new(seed ^ (round << 8) ^ thread);
                    let mut failed = None;
                    for step in 0..40_usize {
                        // All write the same row at the same moment.
                        meet.wait();
                        let n = i64::try_from(next.fetch_add(1, Ordering::SeqCst)).unwrap();
                        let write = Write {
                            server,
                            id: ROWS[step % ROWS.len()],
                            n,
                            tx: &format!("t{thread}s{step}"),
                            earlier: format!("t{}s{}", draws.below(4), draws.below(40)),
                            tag: tag(&format!("t{thread}"), n),
                            draws: &draws,
                        };
                        let kind = kinds[usize::try_from(
                            draws.below(u64::try_from(kinds.len()).unwrap()),
                        )
                        .unwrap()];
                        if let Err(error) = write.make(kind) {
                            failed.get_or_insert((kind, error));
                        }
                    }
                    assert_eq!(failed, None, "round {round}, seed {seed}");
                });
            }
        });
        store.flush().unwrap();
        let memory = shown(&server);
        drop(watching);
        let end = usize::MAX;
        let mut on_disk: BTreeMap<String, Vec<Option<i64>>> = BTreeMap::new();
        for (row, n) in changes(&control, end) {
            on_disk.entry(row).or_default().push(n);
        }
        for (row, seen) in values.lock().unwrap().iter() {
            let disk = on_disk.get(row).map_or(&[][..], Vec::as_slice);
            if !is_in_order(seen, disk) {
                wrong.push(format!("round {round}: {row} was {seen:?} and is {disk:?}"));
            }
        }
        let entries = control.committed();
        let crash =
            begun + usize::try_from(draws.below(u64::try_from(entries - begun).unwrap())).unwrap();
        restarts_at(&control, &path, crash, round);
        drop((room, started, server));
        store.close().unwrap();
        drop(store);
        let again = held::open_again(&control, &path, options);
        let (restarted, after) = serve(&again);
        let mut disk = shown(&after);
        // A room that closed keeps its rows on the disk, and has them again
        // after a start only.
        disk.retain(|row, _| !row.contains(" s") || memory.contains_key(row));
        if disk != memory {
            wrong.push(format!("round {round}: memory {memory:?}, disk {disk:?}"));
        }
        drop((restarted, after));
        held::close(again, &path);
    }
    assert!(
        wrong.is_empty(),
        "seed {seed}, {} of {rounds} rounds:\n{}",
        wrong.len(),
        wrong[..wrong.len().min(5)].join("\n")
    );
}

/// The write of a shared row and one in a partition returns while the disk
/// hangs, and so do the ones after it. Nobody waits for a thread of the
/// partition that waits for a row.
#[test]
fn a_write_to_a_partition_does_not_wait_for_the_disk() {
    let (store, control, path) = held::open("partition-order-hold", options(0));
    let (started, server) = serve(&store);
    server.set(&Room { id: "r".into() }).unwrap();
    store.flush().unwrap();
    let _release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    let writes = {
        let server = Arc::clone(&server);
        spawn(move || {
            for n in 0..200 {
                let rows = [arc(tag("t", n)), arc(reading("r", "ra", n))];
                server.set_batch_any(rows).unwrap();
                server.set(&reading("r", "ra", -n)).unwrap();
            }
            shown(&server)
        })
    };
    let memory = writes.recv_timeout(LIMIT).unwrap();
    assert_eq!(memory.get("Reading ra"), Some(&-199));
    control.set(|disk| disk.hold = false);
    drop((started, server));
    held::close(store, &path);
}

/// Rows of a room that was closed at the start wait for it to open. Whoever
/// writes one of them as the room opens has the later write.
#[test]
fn a_row_that_waited_for_its_room_is_older_than_a_write_to_it() {
    ends(open_rooms, number("MYKO_NODE_STORE_RACE_ROOMS", 150));
}

fn open_rooms(rooms: u64) {
    let options = options(0);
    let (store, control, path) = held::open("partition-order-waits", options);
    let (started, server) = serve(&store);
    let names: Vec<String> = (0..rooms).map(|number| format!("room{number}")).collect();
    for name in &names {
        let room = Room {
            id: name.as_str().into(),
        };
        server.set(&room).unwrap();
        server.set(&reading(name, name, 1)).unwrap();
        server.del(&room).unwrap();
    }
    drop((started, server));
    store.close().unwrap();
    drop(store);

    let store = held::open_again(&control, &path, options);
    let (started, server) = serve(&store);
    let meet = Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for name in &names {
                meet.wait();
                server
                    .set(&Room {
                        id: name.as_str().into(),
                    })
                    .unwrap();
            }
        });
        scope.spawn(|| {
            for name in &names {
                meet.wait();
                // Refused until the room is open.
                while server.set(&reading(name, name, 2)).is_err() {
                    std::hint::spin_loop();
                }
            }
        });
    });
    server.settle();
    let old: Vec<_> = names
        .iter()
        .filter(|name| {
            let room = server.partition(&PartitionKey::new(name.as_str())).unwrap();
            let row = room.entity_snapshot::<Reading>(&ReadingId::from(name.as_str()));
            row.map(|row| row.n) != Some(2)
        })
        .collect();
    assert!(old.is_empty(), "{} of {rooms}: {old:?}", old.len());
    drop((started, server));
    held::close(store, &path);
}

/// A removal by id finds a row that has its place and is not in memory yet.
#[test]
fn a_removal_by_id_removes_a_row_that_is_on_its_way() {
    let options = options(0);
    let (store, control, path) = held::open("partition-order-on-its-way", options);
    let (started, server) = serve(&store);
    server.set(&Room { id: "r".into() }).unwrap();
    let room = server.partition(&PartitionKey::new("r")).unwrap();
    let id = ReadingId::from("a");
    // Nothing is delivered to the room before the batch ends.
    myko::hyphae::batch(|| {
        server
            .set_batch_any([arc(tag("t", 1)), arc(reading("r", "a", 1))])
            .unwrap();
        assert!(room.entity_snapshot::<Reading>(&id).is_none());
        room.del_by_id(Reading::ENTITY_NAME_STATIC, "a").unwrap();
    });
    server.settle();
    assert!(room.entity_snapshot::<Reading>(&id).is_none());
    store.flush().unwrap();
    let last = changes(&control, control.committed()).pop();
    assert_eq!(last, Some(("Reading a".to_owned(), None)));
    drop((room, started, server));
    held::close(store, &path);
}

/// Writes of one room from two threads leave its partition open when its row
/// is there and closed when it is not, as a start would.
#[test]
fn a_room_is_open_when_its_row_is_there() {
    ends(open_and_close, number("MYKO_NODE_STORE_RACE_PAIRS", 4000));
}

fn open_and_close(pairs: u64) {
    let (store, _control, path) = held::open("partition-order-lifecycle", options(0));
    let (started, server) = serve(&store);
    let meet = Barrier::new(2);
    let wrong = AtomicU64::new(0);
    let room = Room { id: "r".into() };
    let key = PartitionKey::new("r");
    std::thread::scope(|scope| {
        for opens in [true, false] {
            let (server, meet, wrong, room, key) = (&server, &meet, &wrong, &room, &key);
            scope.spawn(move || {
                for _ in 0..pairs {
                    meet.wait();
                    if opens {
                        server.set(room).unwrap();
                    } else {
                        server.del(room).unwrap();
                    }
                    meet.wait();
                    if opens {
                        let is_there = server.entity_snapshot::<Room>(&room.id).is_some();
                        if server.partition(key).is_some() != is_there {
                            wrong.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    meet.wait();
                }
            });
        }
    });
    assert_eq!(wrong.into_inner(), 0, "of {pairs}");
    drop((started, server));
    held::close(store, &path);
}
