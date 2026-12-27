//! What memory shows of the rows in partitions, against what a start reads,
//! field by field.
//!
//! A value for memory alone, such as each step of a gesture, can come between
//! two stored writes and can be on its way to the partition when the next one
//! is made. The same row can be written in another partition, or its partition
//! can close and open again. Whatever memory went through, a write that is
//! stored leaves on the disk what it says.
//!
//! The races are short in a normal run. `MYKO_NODE_STORE_RACE_ROUNDS` and
//! `MYKO_NODE_STORE_RACE_SEED` make them longer or other ones, and
//! `MYKO_NODE_STORE_RACE_KINDS`, such as `1,6,7`, takes one set of the ways to
//! write.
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
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use book::Book;
use common::{
    faults::Draws,
    held::{self, Control, LIMIT},
    user::command,
};
use home::Home;
use leaf::Leaf;
use myko::{
    command::CommandHandler as _,
    entities::undo::UndoTransaction,
    hyphae::MapDiff,
    item::AnyItem,
    prelude::*,
    server::{MykoServerContext, PartitionKey, PartitionSchema, PendingWrites},
    wire::{MEvent, MEventType},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use page::Page;
use piece::Piece;
use room::Room;
use sample::Sample;
use tag::Tag;

mod room {
    use myko::prelude::*;

    /// Shared. Setting one opens the partition named by its id.
    #[myko_item(undoable)]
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

mod page {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Lives in the room that it names.
    #[myko_item]
    pub struct Page {
        #[myko_partition_key]
        pub room: Arc<str>,
        pub left: i64,
        pub right: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub more: Option<i64>,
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
    }
}

mod book {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Lives in the room that it names.
    #[myko_item]
    pub struct Book {
        #[myko_partition_key]
        pub room: Arc<str>,
    }
}

mod leaf {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::book::{Book, BookId};

    /// Lives in a room, and goes with the book that it belongs to.
    #[myko_item]
    pub struct Leaf {
        #[myko_partition_key]
        pub room: Arc<str>,
        #[belongs_to(Book)]
        pub book_id: BookId,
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
        pub left: i64,
        pub right: i64,
    }
}

type Server = Arc<MykoServerContext>;
/// The rows of the rooms by type, id and room.
type Rows = BTreeMap<String, serde_json::Value>;

const NOTHING: [Arc<dyn AnyItem>; 0] = [];

fn number(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |set| set.parse().unwrap())
}

fn rounds(or: u64) -> u64 {
    number("MYKO_NODE_STORE_RACE_ROUNDS", or)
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

fn serve(store: &Arc<NodeStore>) -> (MykoServer, Server) {
    let started = MykoServer::builder()
        .with_store(store.clone())
        .with_partitions(schema())
        .build();
    started.load_store().unwrap();
    let server = Arc::new(started.ctx());
    (started, server)
}

fn options() -> StoreOptions {
    StoreOptions {
        retry_delay: Duration::from_millis(5),
        flush_limit: Some(Duration::from_secs(60)),
        ..StoreOptions::default()
    }
}

fn arc(item: impl AnyItem) -> Arc<dyn AnyItem> {
    Arc::new(item)
}

fn tag(id: &str, n: i64) -> Tag {
    Tag { id: id.into(), n }
}

fn room(id: &str) -> Room {
    Room { id: id.into() }
}

/// A page of the room `r`.
fn page(id: &str, left: i64, right: i64) -> Page {
    Page {
        id: id.into(),
        room: "r".into(),
        left,
        right,
        more: None,
    }
}

fn home(id: &str, room: &str) -> Home {
    Home {
        id: id.into(),
        room: room.into(),
    }
}

fn sample(id: &str, left: i64, right: i64) -> Sample {
    Sample {
        id: id.into(),
        left,
        right,
    }
}

/// These stay open.
const ROOMS: [&str; 2] = ["r", "q"];

/// Every row in [`ROOMS`], as memory shows it.
fn shown(server: &Server) -> Rows {
    server.settle();
    let mut all = Rows::new();
    for name in ROOMS {
        let Some(room) = server.partition(&PartitionKey::new(name)) else {
            continue;
        };
        for ty in ["Page", "Sample", "Piece"] {
            for (id, row) in room.registry.get_or_create(ty).snapshot() {
                all.insert(format!("{ty} {id} in {name}"), row.to_value());
            }
        }
    }
    all
}

struct Run {
    store: Arc<NodeStore>,
    control: Arc<Control>,
    path: PathBuf,
    started: MykoServer,
    server: Server,
}

impl Run {
    fn new(name: &str) -> Self {
        let (store, control, path) = held::open(&format!("partition-rows-{name}"), options());
        let (started, server) = serve(&store);
        for name in ROOMS {
            server.set(&room(name)).unwrap();
        }
        Self {
            store,
            control,
            path,
            started,
            server,
        }
    }

    fn room(&self) -> Arc<MykoServerContext> {
        Arc::new(self.server.partition(&PartitionKey::new("r")).unwrap())
    }

    /// What memory shows now, and what a start shows of the same disk.
    fn ends(self) -> (Rows, Rows) {
        self.store.flush().unwrap();
        let memory = shown(&self.server);
        drop((self.started, self.server));
        self.store.close().unwrap();
        drop(self.store);
        let again = held::open_again(&self.control, &self.path, options());
        let (restarted, after) = serve(&again);
        let disk = shown(&after);
        drop((restarted, after));
        held::close(again, &self.path);
        (memory, disk)
    }

    fn ends_as_shown(self) {
        let (memory, disk) = self.ends();
        assert_eq!(memory, disk);
    }
}

/// A sample in the room `r`.
fn place(server: &Server, id: &str) {
    server.set(&home(id, "r")).unwrap();
    server.set(&sample(id, 1, 1)).unwrap();
}

/// Runs `make` in many rounds and lists the rows of the first one after which
/// a start showed another row than memory.
fn race(name: &str, rounds: u64, make: impl Fn(u64, &Run)) {
    let mut wrong = 0_u64;
    let mut first = None;
    for round in 0..rounds {
        let run = Run::new(&format!("{name}-{round}"));
        make(round, &run);
        let (memory, disk) = run.ends();
        if memory != disk {
            wrong += 1;
            let rows: BTreeSet<_> = memory.keys().chain(disk.keys()).collect();
            let differ: Vec<_> = rows
                .into_iter()
                .filter(|row| memory.get(*row) != disk.get(*row))
                .map(|row| format!("{row}: {:?} and {:?}", memory.get(row), disk.get(row)))
                .collect();
            first.get_or_insert((round, differ));
        }
    }
    assert_eq!(wrong, 0, "of {rounds} rounds of {name}, first {first:#?}");
}

// Values for memory alone.

/// Both are queued for the partition before either is applied.
#[test]
fn a_value_for_memory_and_its_commit_in_one_batch() {
    let run = Run::new("one-batch");
    place(&run.server, "s");
    myko::hyphae::batch(|| {
        run.server.set_transient(&sample("s", 7, 1)).unwrap();
        run.server.set(&sample("s", 7, 1)).unwrap();
    });
    run.ends_as_shown();
}

/// Both follow a shared row to the partition.
#[test]
fn a_value_for_memory_and_its_commit_from_a_delivery() {
    let run = Run::new("delivery");
    run.server.set(&page("p", 1, 1)).unwrap();
    let writer = Arc::clone(&run.server);
    let tags = run.server.registry.get_or_create(Tag::ENTITY_NAME_STATIC);
    let made = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&made);
    let guard = tags.subscribe_diffs(move |diff| {
        if matches!(diff, MapDiff::Initial { .. }) {
            return;
        }
        count.fetch_add(1, Ordering::SeqCst);
        writer.set_transient(&page("p", 7, 1)).unwrap();
        writer.set(&page("p", 7, 1)).unwrap();
    });
    run.server.set(&tag("t", 1)).unwrap();
    run.server.settle();
    assert_eq!(made.load(Ordering::SeqCst), 1);
    drop(guard);
    run.ends_as_shown();
}

/// Writes `first` behind a shared row. A writer that does not wait for the
/// partition then writes `value` for memory alone, and stores it.
fn behind(name: &str, first: &Page, value: &Page) {
    let run = Run::new(name);
    let server = &run.server;
    server.set(&page("p", 1, 1)).unwrap();
    myko::hyphae::batch(|| {
        server
            .set_batch_any([arc(tag("t", 1)), arc(first.clone())])
            .unwrap();
        let ((), _writes) = PendingWrites::capture(|| {
            server.set_transient(value).unwrap();
            server.set(value).unwrap();
        });
    });
    run.ends_as_shown();
}

#[test]
fn a_value_for_memory_and_its_commit_behind_other_writes() {
    behind("behind", &page("p", 5, 1), &page("p", 7, 1));
}

/// The commit has the value that the field had two writes before.
#[test]
fn a_commit_puts_back_a_field_that_a_write_on_its_way_changed() {
    behind("back", &page("p", 5, 5), &page("p", 1, 5));
}

/// Who is told that a value is stored finds it after a start.
#[test]
fn a_value_for_memory_does_not_make_the_answer_to_its_commit_wrong() {
    let run = Run::new("answer");
    let server = &run.server;
    place(server, "s");
    let (done, unstored) = server.operate(|| {
        myko::hyphae::batch(|| {
            server.set_transient(&sample("s", 7, 1))?;
            server.set(&sample("s", 7, 1))
        })
    });
    done.unwrap();
    unstored.wait().unwrap();
    let (_, disk) = run.ends();
    assert_eq!(disk["Sample s in r"]["left"], 7);
}

fn twenty() -> Vec<String> {
    (0..20).map(|number| format!("s{number}")).collect()
}

/// One thread sends values for memory alone, another stores the same ones.
#[test]
fn values_for_memory_and_their_commits_from_two_threads() {
    race("two-threads", rounds(20), |_, run| {
        let server = &run.server;
        let ids = twenty();
        for id in &ids {
            place(server, id);
        }
        let meet = Barrier::new(2);
        std::thread::scope(|scope| {
            for commits in [false, true] {
                let (meet, ids) = (&meet, &ids);
                scope.spawn(move || {
                    for left in 7..17 {
                        for id in ids {
                            meet.wait();
                            let row = sample(id, left, 1);
                            let done = if commits {
                                server.set(&row)
                            } else {
                                server.set_transient(&row)
                            };
                            done.unwrap();
                        }
                    }
                });
            }
        });
        commit(server);
    });
}

/// One thread sends three values for memory alone and stores the last one.
#[test]
fn a_gesture_of_one_thread() {
    race("gesture", rounds(20), |_, run| {
        let server = &run.server;
        for id in twenty() {
            place(server, &id);
            server.set(&page(&id, 1, 1)).unwrap();
            for left in [5, 6, 7] {
                server.set_transient(&sample(&id, left, 1)).unwrap();
                server.set_transient(&page(&id, left, 1)).unwrap();
            }
            server.set(&sample(&id, 7, 1)).unwrap();
            server.set(&page(&id, 7, 1)).unwrap();
        }
    });
}

// Rows whose partition does not have all that the disk has.

/// A field that the last write leaves out is not on the disk.
#[test]
fn a_row_that_is_written_in_another_room_has_the_fields_of_the_last_write() {
    let run = Run::new("moved-fields");
    let mut row = page("p", 1, 1);
    row.more = Some(4);
    run.server.set(&row).unwrap();
    row.room = "q".into();
    row.more = None;
    run.server.set(&row).unwrap();
    let (memory, disk) = run.ends();
    let row = "Page p in q";
    assert!(memory.contains_key(row));
    assert_eq!(memory.get(row), disk.get(row));
}

#[test]
fn a_write_after_its_room_opened_again_says_all_of_the_row() {
    let run = Run::new("reopened-fields");
    let mut row = page("p", 1, 1);
    row.more = Some(4);
    run.server.set(&row).unwrap();
    run.server.del(&room("r")).unwrap();
    run.server.set(&room("r")).unwrap();
    row.more = None;
    run.server.set(&row).unwrap();
    run.ends_as_shown();
}

#[test]
fn a_row_that_was_removed_in_its_room_can_be_set_again() {
    let run = Run::new("removed-in-room");
    place(&run.server, "s");
    run.room()
        .del_by_id(Sample::ENTITY_NAME_STATIC, "s")
        .unwrap();
    run.server.set(&sample("s", 1, 1)).unwrap();
    run.ends_as_shown();
}

#[test]
fn a_field_that_was_changed_in_its_room_can_be_put_back() {
    let run = Run::new("replaced-in-room");
    place(&run.server, "s");
    run.room()
        .replace_batch_any([arc(sample("s", 5, 1))], NOTHING)
        .unwrap();
    run.server.set(&sample("s", 1, 1)).unwrap();
    run.ends_as_shown();
}

#[test]
fn a_row_that_is_set_into_another_room_leaves_the_first_one() {
    let run = Run::new("moved");
    let mut row = page("p", 1, 1);
    run.server.set(&row).unwrap();
    row.room = "q".into();
    run.server.set(&row).unwrap();
    run.ends_as_shown();
}

#[test]
fn a_room_that_opens_again_has_its_rows() {
    let run = Run::new("reopened");
    run.server.set(&page("p", 1, 1)).unwrap();
    run.server.del(&room("r")).unwrap();
    run.server.set(&room("r")).unwrap();
    run.ends_as_shown();
}

/// A room that has not finished to close opens again. What it still had to
/// apply removes a row, and the room does not come back with that row.
#[test]
fn a_room_that_opens_again_applies_what_it_had_admitted() {
    let run = Run::new("reopened-while-closing");
    let server = &run.server;
    let whole = tag("whole", 1);
    server.set(&whole).unwrap();
    let piece = Piece {
        id: "piece".into(),
        room: "r".into(),
        tag_id: "whole".into(),
    };
    server.set(&piece).unwrap();
    myko::hyphae::batch(|| {
        server.del(&whole).unwrap();
        server.del(&room("r")).unwrap();
        server.set(&room("r")).unwrap();
    });
    assert_eq!(shown(server), Rows::new());
    run.ends_as_shown();
}

/// Pages leave a closed room for another one while it opens with them.
#[test]
fn a_page_that_leaves_while_its_room_opens_is_not_in_it() {
    let run = Run::new("leaves-while-opening");
    let server = &run.server;
    let pages = 3000;
    let of = |number: usize, name: &str| Page {
        room: name.into(),
        ..page(&format!("p{number}"), 1, 1)
    };
    server.set(&room("s")).unwrap();
    for number in 0..pages {
        server.set(&of(number, "s")).unwrap();
    }
    for turn in 0..8 {
        server.del(&room("s")).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let meet = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                meet.wait();
                server.set(&room("s")).unwrap();
            });
            meet.wait();
            for number in (turn * 300)..(turn * 300 + 300) {
                server.set(&of(number, "q")).unwrap();
            }
        });
        server.settle();
        let count = |name: &str| {
            let room = server.partition(&PartitionKey::new(name)).unwrap();
            room.registry.get_or_create("Page").snapshot().len()
        };
        let left = (turn + 1) * 300;
        assert_eq!(
            (count("s"), count("q")),
            (pages - left, left),
            "turn {turn}"
        );
    }
    run.ends_as_shown();
}

/// Several threads move, change and remove the same pieces at the same moment.
/// Each piece is in one room at the end, the one that a start puts it in, and
/// the removal of what it belongs to finds it there.
#[test]
fn a_piece_that_threads_move_at_once_is_in_one_room() {
    for round in 0..rounds(60) {
        let run = Run::new(&format!("moved-at-once-{round}"));
        let server = &run.server;
        for id in ["one", "two", "none"] {
            server.set(&tag(id, 0)).unwrap();
        }
        // The first removal makes the index of what belongs to a tag. From here
        // on every write keeps it.
        server.del(&tag("none", 0)).unwrap();
        let meet = Barrier::new(3);
        std::thread::scope(|scope| {
            for thread in 0..3_u64 {
                let (server, meet) = (server, &meet);
                scope.spawn(move || {
                    let draws = Draws::new((round << 8) ^ thread ^ 0x51_1de5);
                    let pick = |of: [&'static str; 2]| of[usize::from(draws.below(2) == 1)];
                    for step in 0..40 {
                        meet.wait();
                        let piece = Piece {
                            id: format!("piece{}", step / 2).as_str().into(),
                            room: pick(["r", "q"]).into(),
                            tag_id: pick(["one", "two"]).into(),
                        };
                        match draws.below(6) {
                            0 => server.del(&piece).unwrap(),
                            1 | 2 => server
                                .set_batch_any([arc(tag("t", step)), arc(piece)])
                                .unwrap(),
                            _ => server.set(&piece).unwrap(),
                        }
                    }
                });
            }
        });
        server.settle();
        let rows = shown(server);
        let ids: BTreeSet<_> = rows.keys().map(|row| row.split(" in ").next()).collect();
        assert_eq!(ids.len(), rows.len(), "round {round}: {rows:?}");
        if round % 2 == 0 {
            for id in ["one", "two"] {
                server.del(&tag(id, 0)).unwrap();
            }
            assert_eq!(shown(server), Rows::new(), "round {round}");
        }
        run.ends_as_shown();
    }
}

/// A removal says which row, and what that was once. The book is in another room
/// by now, and what belongs to it there goes with it.
#[test]
fn a_removal_with_an_old_room_removes_the_row_where_it_is() {
    let run = Run::new("old-room");
    let server = &run.server;
    let book = |name: &str| Book {
        id: "b".into(),
        room: name.into(),
    };
    server.set(&book("r")).unwrap();
    server.set(&book("q")).unwrap();
    let leaf = Leaf {
        id: "l".into(),
        room: "q".into(),
        book_id: "b".into(),
    };
    server.set(&leaf).unwrap();
    server.del(&book("r")).unwrap();
    let room = server.partition(&PartitionKey::new("q")).unwrap();
    for ty in [Book::ENTITY_NAME_STATIC, Leaf::ENTITY_NAME_STATIC] {
        let left = room.registry.get_or_create(ty).snapshot().len();
        assert_eq!(left, 0, "{ty}");
    }
    drop(room);
    run.ends_as_shown();
}

/// The home of a sample moves while others write the sample, with and without
/// its route.
#[test]
fn a_sample_that_moves_while_threads_write_it_has_the_last_write() {
    for round in 0..rounds(60) {
        let run = Run::new(&format!("moves-while-written-{round}"));
        let server = &run.server;
        place(server, "s");
        let meet = Barrier::new(3);
        std::thread::scope(|scope| {
            for thread in 0..3_u64 {
                let (server, meet) = (server, &meet);
                scope.spawn(move || {
                    let draws = Draws::new((round << 8) ^ thread ^ 0x3a_11);
                    for step in 0..40 {
                        meet.wait();
                        let name = if draws.below(2) == 0 { "r" } else { "q" };
                        let row = sample("s", step, i64::try_from(thread).unwrap());
                        if thread == 0 {
                            server.set(&home("s", name)).unwrap();
                            continue;
                        }
                        let room = server.partition(&PartitionKey::new(name)).unwrap();
                        match draws.below(4) {
                            0 => drop(room.del_by_id(Sample::ENTITY_NAME_STATIC, "s").unwrap()),
                            1 => server.set(&row).unwrap(),
                            _ => drop(room.replace_batch_any([arc(row)], NOTHING).unwrap()),
                        }
                    }
                });
            }
        });
        let (memory, disk) = run.ends();
        assert_eq!(memory, disk, "round {round}");
    }
}

/// The room is closed by a user and comes back with an undo, at once or after
/// it has let go of everything. Meanwhile one of its rows is removed.
#[test]
fn an_undo_of_the_end_of_a_room_brings_its_rows_back() {
    for pause in [0, 50] {
        let run = Run::new(&format!("undone-{pause}"));
        place(&run.server, "s");
        run.server.set(&page("p", 1, 1)).unwrap();
        let before = shown(&run.server);
        let ctx = command(&run.server, "ann", "closes");
        let (closed, unstored) = run.server.operate(|| ctx.emit_del(&room("r")));
        closed.unwrap();
        unstored.wait().unwrap();
        // The transaction ends with its last context.
        drop(ctx);
        std::thread::sleep(Duration::from_millis(pause));
        assert_eq!(shown(&run.server), Rows::new());
        let undo = UndoTransaction {
            transaction_id: "closes".into(),
        };
        let ctx = command(&run.server, "ann", "undoes");
        let (undone, unstored) = run.server.operate(|| undo.execute(ctx));
        undone.unwrap();
        unstored.wait().unwrap();
        assert_eq!(shown(&run.server), before);
        run.ends_as_shown();
    }
}

#[test]
fn a_removal_reaches_the_rows_of_a_room_that_opened_again() {
    let run = Run::new("reopened-cascade");
    let whole = tag("whole", 1);
    run.server.set(&whole).unwrap();
    let piece = Piece {
        id: "piece".into(),
        room: "r".into(),
        tag_id: "whole".into(),
    };
    run.server.set(&piece).unwrap();
    run.server.del(&room("r")).unwrap();
    run.server.set(&room("r")).unwrap();
    run.server.del(&whole).unwrap();
    run.ends_as_shown();
}

#[test]
fn a_row_that_was_removed_in_its_room_does_not_move() {
    let run = Run::new("removed-moves");
    place(&run.server, "s");
    run.room()
        .del_by_id(Sample::ENTITY_NAME_STATIC, "s")
        .unwrap();
    run.server.set(&home("s", "q")).unwrap();
    run.ends_as_shown();
}

/// Two threads make a sample and its home at the same moment, both for the
/// first time.
#[test]
fn a_row_that_is_made_together_with_its_home_is_in_its_room() {
    let pairs = 500;
    let mut missing = 0;
    for round in 0..rounds(20) {
        let run = Run::new(&format!("made-together-{round}"));
        let meet = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for number in 0..pairs {
                    meet.wait();
                    run.server.set(&home(&format!("s{number}"), "r")).unwrap();
                    meet.wait();
                    meet.wait();
                }
            });
            for number in 0..pairs {
                let id = format!("s{number}");
                meet.wait();
                run.server.set(&sample(&id, 1, 1)).unwrap();
                meet.wait();
                // The next home would bring the row in.
                if !shown(&run.server).contains_key(&format!("Sample {id} in r")) {
                    missing += 1;
                }
                meet.wait();
            }
        });
        drop(run.ends());
    }
    assert_eq!(missing, 0, "of {pairs} pairs in each round");
}

/// A page is in one room, whichever way it comes to another one, and wherever
/// the room that it leaves is at that moment.
#[test]
fn a_page_is_never_in_two_rooms() {
    let run = Run::new("one-place");
    let server = &run.server;
    let to = |id: &str, name: &str| Page {
        room: name.into(),
        ..page(id, 2, 2)
    };
    let room_of = |name: &str| server.partition(&PartitionKey::new(name)).unwrap();
    for id in ["set", "live", "behind", "replace", "closed", "waits"] {
        server.set(&page(id, 1, 1)).unwrap();
    }
    server.set(&to("set", "q")).unwrap();
    server.set_transient(&to("live", "q")).unwrap();
    server.set(&to("live", "q")).unwrap();
    server
        .set_batch_any([arc(tag("t", 1)), arc(to("behind", "q"))])
        .unwrap();
    room_of("q")
        .replace_batch_any([arc(to("replace", "q"))], NOTHING)
        .unwrap();
    // Out of a room that is closed, and into one that is.
    server.set(&room("s")).unwrap();
    server.set(&to("closed", "s")).unwrap();
    server.set(&to("waits", "s")).unwrap();
    server.del(&room("s")).unwrap();
    server.set(&to("closed", "q")).unwrap();
    server.set(&room("s")).unwrap();
    server.settle();
    let ids = |name: &str| -> BTreeSet<String> {
        let pages = room_of(name).registry.get_or_create("Page").snapshot();
        pages.into_iter().map(|(id, _)| id.to_string()).collect()
    };
    let named =
        |ids: &[&str]| -> BTreeSet<String> { ids.iter().map(ToString::to_string).collect() };
    assert_eq!(ids("r"), named(&[]));
    assert_eq!(
        ids("q"),
        named(&["set", "live", "behind", "replace", "closed"])
    );
    assert_eq!(ids("s"), named(&["waits"]));
    let refused = room_of("r").replace_batch_any([arc(to("set", "q"))], NOTHING);
    assert!(refused.is_err(), "a replacement in r cannot write into q");
    run.ends_as_shown();
}

/// Who watches the room that a page leaves is told that it is gone.
#[test]
fn a_reader_of_the_room_sees_a_page_leave() {
    let run = Run::new("sees-leave");
    run.server.set(&page("p", 1, 1)).unwrap();
    let room = run.room();
    let left = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&left);
    let pages = room.registry.get_or_create(Page::ENTITY_NAME_STATIC);
    let guard = room.in_domain(|| {
        pages.subscribe_diffs(move |diff| {
            if matches!(diff, MapDiff::Remove { .. }) {
                count.fetch_add(1, Ordering::SeqCst);
            }
        })
    });
    let mut moved = page("p", 1, 1);
    moved.room = "q".into();
    run.server.set(&moved).unwrap();
    assert_eq!(left.load(Ordering::SeqCst), 1);
    drop((guard, pages, room));
    run.ends_as_shown();
}

/// A context that was taken before its room closed and opened again removes a
/// row of the room as it is now.
#[test]
fn a_removal_through_an_old_context_reaches_the_room() {
    let run = Run::new("old-context");
    let old = run.room();
    run.server.set(&page("p", 1, 1)).unwrap();
    run.server.del(&room("r")).unwrap();
    let refused = old.del_by_id(Page::ENTITY_NAME_STATIC, "p");
    assert!(refused.is_err(), "the room is closed");
    std::thread::sleep(Duration::from_millis(50));
    run.server.set(&room("r")).unwrap();
    assert!(shown(&run.server).contains_key("Page p in r"));
    old.del_by_id(Page::ENTITY_NAME_STATIC, "p").unwrap();
    assert_eq!(shown(&run.server), Rows::new());
    drop(old);
    run.ends_as_shown();
}

/// A routed write waits in the room behind others when its row is removed by
/// its id. The write does not bring the row back, and neither does a move.
#[test]
fn a_routed_row_that_is_removed_on_its_way_stays_gone() {
    let run = Run::new("removed-on-its-way");
    let server = &run.server;
    server.set(&home("s", "r")).unwrap();
    myko::hyphae::batch(|| {
        server
            .set_batch_any([arc(tag("t", 1)), arc(sample("s", 1, 1))])
            .unwrap();
        run.room()
            .del_by_id(Sample::ENTITY_NAME_STATIC, "s")
            .unwrap();
    });
    assert_eq!(shown(server), Rows::new());
    server.set(&home("s", "q")).unwrap();
    assert_eq!(shown(server), Rows::new());
    run.ends_as_shown();
}

/// Code in the domain of a room writes a shared row, and who hears of that
/// writes a row that hashes to the same lock now and then. Nothing that a write
/// sets off may run while the write holds its row.
#[test]
fn a_shared_write_from_the_domain_of_a_room_ends() {
    let run = Run::new("from-domain");
    let server = &run.server;
    server.set(&page("p1", 1, 1)).unwrap();
    let writer = Arc::clone(server);
    let tags = server.registry.get_or_create(Tag::ENTITY_NAME_STATIC);
    let guard = tags.subscribe_diffs(move |diff| {
        if !matches!(diff, MapDiff::Initial { .. }) {
            writer.set(&page("p1", 7, 1)).unwrap();
        }
    });
    let (server, room) = (Arc::clone(server), run.room());
    held::spawn(move || {
        // A hang takes two rows with the same one of 256 locks. So many writes
        // find such a pair as good as always.
        for n in 0..12_000 {
            let one = tag(&format!("t{n}"), n);
            match n % 3 {
                0 => room.in_domain(|| server.set(&one)).unwrap(),
                1 => room
                    .in_domain(|| server.replace_batch_any([arc(one)], NOTHING))
                    .unwrap(),
                _ => {
                    let last = format!("t{}", n - 1);
                    let removal = || server.del_by_id(Tag::ENTITY_NAME_STATIC, &last);
                    room.in_domain(removal).unwrap();
                }
            }
        }
    })
    .recv_timeout(LIMIT)
    .expect("a write hung or failed");
    drop((guard, tags));
    run.ends_as_shown();
}

/// The command that was cut removed the book and made it again in another room.
/// What belongs to it stays, also while that room is closed.
#[test]
fn a_start_removes_nothing_of_a_row_that_was_made_again_in_another_room() {
    for to in ["q", "s"] {
        let options = || StoreOptions {
            gap: Duration::ZERO,
            ..options()
        };
        let (store, control, path) = held::open(&format!("partition-rows-again-{to}"), options());
        let (started, server) = serve(&store);
        for name in ["r", "q", "s"] {
            server.set(&room(name)).unwrap();
        }
        let book = |name: &str| Book {
            id: "b".into(),
            room: name.into(),
        };
        server.set(&book("r")).unwrap();
        server.del(&room("s")).unwrap();
        let ctx = command(&server, "ann", "again");
        let (cut, folder) = {
            let (cut, _unstored) = server.operate(|| {
                ctx.emit_del(&book("r")).unwrap();
                if to == "s" {
                    ctx.emit_set(&room("s")).unwrap();
                }
                ctx.emit_set(&book(to)).unwrap();
                if to == "s" {
                    ctx.emit_del(&room("s")).unwrap();
                }
                let leaf = Leaf {
                    id: "l".into(),
                    room: "r".into(),
                    book_id: "b".into(),
                };
                ctx.emit_set(&leaf).unwrap();
                store.flush().unwrap();
                let end = *control.ends().last().unwrap();
                held::cut(
                    &control,
                    &path,
                    end,
                    &format!("partition-rows-again-cut-{to}"),
                )
            });
            cut
        };
        drop((ctx, started, server));
        held::close(store, &path);
        let store = held::open_again(&cut, &folder, options());
        let (started, server) = serve(&store);
        assert_eq!(server.interrupted_commands().len(), 1);
        started.establish_relations();
        server.settle();
        let leaves = server
            .partition(&PartitionKey::new("r"))
            .unwrap()
            .registry
            .get_or_create(Leaf::ENTITY_NAME_STATIC);
        assert_eq!(leaves.snapshot().len(), 1, "the book is in {to}");
        drop((leaves, started, server));
        held::close(store, &folder);
    }
}

// All of it at once.

const PAGES: [&str; 3] = ["a", "b", "c"];
const SAMPLES: [&str; 2] = ["one", "two"];

/// The ways to write that meet in one race.
const SETS: [&[u64]; 10] = [
    &[0, 1],
    &[0, 1, 2],
    &[1, 6, 7],
    &[3, 4],
    &[3, 4, 5, 8],
    &[0, 1, 6, 9, 10, 11],
    &[0, 1, 3, 13],
    &[0, 1, 12],
    &[0, 1, 14],
    &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
];

fn make(run: &Run, kind: u64, step: usize, n: i64, draws: &Draws) {
    let server = &run.server;
    let id = PAGES[step % PAGES.len()];
    let sample_id = SAMPLES[step % SAMPLES.len()];
    // Few values, so that a write often has one that the row had before.
    let (left, right) = (n % 3, (n / 3) % 3);
    let page = page(id, left, right);
    let sample = sample(sample_id, left, right);
    let beside = || arc(tag("beside", n));
    let is_heads = || draws.below(2) == 0;
    let third = room("s");
    let done = match kind {
        // Stored, at once and behind a shared row.
        0 => server.set(&page),
        1 => server.set_batch_any([beside(), arc(page)]),
        // For memory alone.
        2 => run.room().set_transient(&page),
        // The same three for a row that another one routes.
        3 => server.set(&sample),
        4 => server.set_transient(&sample),
        5 => server.set_batch_any([beside(), arc(sample)]),
        // A writer that does not wait for the room.
        6 => PendingWrites::capture(|| server.set(&page)).0,
        7 => PendingWrites::capture(|| server.set_transient(&page)).0,
        // The routed row moves.
        8 => server.set(&home(sample_id, if is_heads() { "r" } else { "q" })),
        // Removals.
        9 => run.room().del_by_id(Page::ENTITY_NAME_STATIC, id),
        10 => server.del(&page),
        // A replace in the room.
        11 => run.room().replace_batch_any([arc(page)], NOTHING),
        // Another room opens and closes.
        12 if is_heads() => server.set(&third),
        12 => server.del(&third),
        // A shared row of another node.
        13 => {
            let event = MEvent::from_item(&tag("of a peer", n), MEventType::SET, "peer");
            server.peer_rows().show(&[event], |_, _| false).map(drop)
        }
        // The same row in another room, which can be closed by then.
        _ => {
            server.set(&third).unwrap();
            let mut there = page;
            there.room = "s".into();
            drop(server.set_batch_any([beside(), arc(there)]));
            Ok(())
        }
    };
    done.unwrap();
}

/// Stores every row as memory shows it now, one after another.
fn commit(server: &Server) {
    server.settle();
    for name in ROOMS {
        let room = server.partition(&PartitionKey::new(name)).unwrap();
        for ty in ["Page", "Sample"] {
            for (_, row) in room.registry.get_or_create(ty).snapshot() {
                server.set_batch_any([row]).unwrap();
            }
        }
    }
    server.settle();
}

/// Four threads write the rows of a room. Then each row is stored as memory
/// shows it, and a start shows the same.
#[test]
fn a_start_shows_each_row_as_it_was_stored_last() {
    let rounds = rounds(8);
    let seed = number("MYKO_NODE_STORE_RACE_SEED", 0x5eed_0f0f);
    let chosen = std::env::var("MYKO_NODE_STORE_RACE_KINDS").map(|set| {
        let kinds = set.split(',').map(|kind| kind.trim().parse().unwrap());
        vec![kinds.collect::<Vec<u64>>()]
    });
    let sets = chosen.unwrap_or_else(|_| SETS.iter().map(|set| set.to_vec()).collect());
    let all = rounds * u64::try_from(sets.len()).unwrap();
    // A thread that failed leaves the others waiting for it.
    let limit = LIMIT + Duration::from_millis(600) * u32::try_from(all).unwrap();
    held::spawn(move || {
        for kinds in &sets {
            race(&format!("seed {seed}, {kinds:?}"), rounds, |round, run| {
                write_at_once(run, kinds, seed ^ (round << 8));
            });
        }
    })
    .recv_timeout(limit)
    .expect("the race failed or did not end");
}

fn write_at_once(run: &Run, kinds: &[u64], seed: u64) {
    for id in PAGES {
        run.server.set(&page(id, 0, 0)).unwrap();
    }
    for id in SAMPLES {
        place(&run.server, id);
    }
    let (next, meet) = (AtomicU64::new(1), Barrier::new(4));
    std::thread::scope(|scope| {
        for thread in 0..4_u64 {
            let (next, meet) = (&next, &meet);
            scope.spawn(move || {
                let draws = Draws::new(seed ^ thread);
                for step in 0..40_usize {
                    meet.wait();
                    let n = i64::try_from(next.fetch_add(1, Ordering::SeqCst)).unwrap();
                    let kind = draws.below(u64::try_from(kinds.len()).unwrap());
                    let kind = kinds[usize::try_from(kind).unwrap()];
                    make(run, kind, step, n, &draws);
                }
            });
        }
    });
    commit(&run.server);
}
