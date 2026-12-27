//! Random histories of rows in rooms that open and close all the time, against
//! a plain model.
//!
//! The model knows three things of a row: what it holds, which room it names,
//! and what of that is stored. It knows nothing of how a room opens, closes or
//! gets its rows. After each history every room opens, and memory shows what
//! the model has. A start on the same disk shows what the model has as stored.
//!
//! Each thread writes rows of its own, so the model knows what comes of them.
//! The rooms belong to all threads. A write to a room that is closed is
//! refused, and then the row is as before.
//!
//! `MYKO_NODE_STORE_RACE_ROUNDS` and `MYKO_NODE_STORE_RACE_SEED` make the run
//! longer or another one.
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
    sync::{Arc, Barrier},
    time::Duration,
};

use common::{
    faults::Draws,
    held::{self, LIMIT},
    user::command,
};
use home::Home;
use myko::{
    command::CommandHandler as _,
    entities::undo::UndoTransaction,
    item::AnyItem,
    prelude::*,
    server::{MykoServerContext, PartitionKey, PartitionSchema, PendingWrites, PersistError},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use page::Page;
use room::Room;
use sample::Sample;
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

mod page {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Lives in the room that it names.
    #[myko_item]
    pub struct Page {
        #[myko_partition_key]
        pub room: Arc<str>,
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

type Server = Arc<MykoServerContext>;

const ROOMS: [&str; 4] = ["r", "q", "s", "t"];
/// No room has this name.
const NOWHERE: &str = "nowhere";
const NOTHING: [Arc<dyn AnyItem>; 0] = [];
/// The ways to write.
const KINDS: u64 = 18;

fn number(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |set| set.parse().unwrap())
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
        gap: Duration::ZERO,
        ..StoreOptions::default()
    }
}

fn arc(item: impl AnyItem) -> Arc<dyn AnyItem> {
    Arc::new(item)
}

fn room(id: &str) -> Room {
    Room { id: id.into() }
}

fn page(id: &str, (room, n): &(String, i64)) -> Page {
    Page {
        id: id.into(),
        room: room.as_str().into(),
        n: *n,
    }
}

/// The room and the value of each row, by its id.
type Rows = BTreeMap<String, (String, i64)>;

/// What a thread knows of its rows, in memory or on the disk.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
struct Known {
    pages: Rows,
    homes: BTreeMap<String, String>,
    samples: BTreeMap<String, i64>,
}

impl Known {
    /// What the rooms show of it when they are all open. A row is once in it,
    /// so one that memory shows in two rooms differs.
    fn shows(&self) -> Vec<(String, String, i64)> {
        let pages = self
            .pages
            .iter()
            .map(|(id, (room, n))| (room.clone(), id.clone(), *n));
        let samples = self.samples.iter().filter_map(|(id, n)| {
            let room = self.homes.get(id).filter(|room| *room != NOWHERE)?;
            Some((room.clone(), id.clone(), *n))
        });
        let mut all: Vec<_> = pages.chain(samples).collect();
        all.sort();
        all
    }
}

#[derive(Clone, Default)]
struct Model {
    memory: Known,
    disk: Known,
}

impl Model {
    fn both(&mut self, change: impl Fn(&mut Known)) {
        change(&mut self.memory);
        change(&mut self.disk);
    }
}

/// Every row in the rooms that are open, as memory shows it.
fn shown(server: &Server) -> Vec<(String, String, i64)> {
    server.settle();
    let mut all = Vec::new();
    for name in ROOMS {
        let Some(room) = server.partition(&PartitionKey::new(name)) else {
            continue;
        };
        for ty in [Page::ENTITY_NAME_STATIC, Sample::ENTITY_NAME_STATIC] {
            for (id, row) in room.registry.get_or_create(ty).snapshot() {
                let row = row.to_value();
                if let Some(names) = row.get("room") {
                    assert_eq!(names, name, "{id}");
                }
                all.push((name.to_owned(), id.to_string(), row["n"].as_i64().unwrap()));
            }
        }
    }
    all.sort();
    all
}

/// One thread of a history: its rows, and what it did last.
struct Writer<'a> {
    name: String,
    draws: &'a Draws,
    model: Model,
    /// The last command that a user can undo, and the rows before it.
    last: Option<(String, Known)>,
    /// Rooms as this thread found them, which others may have closed and
    /// opened since.
    found: Vec<Server>,
    step: u64,
}

impl Writer<'_> {
    fn pick<'b>(&self, of: &[&'b str]) -> &'b str {
        of[usize::try_from(self.draws.below(of.len() as u64)).unwrap()]
    }

    fn id(&self, kind: &str) -> String {
        format!("{kind}{}{}", self.name, self.draws.below(3))
    }

    fn beside(&self) -> Arc<dyn AnyItem> {
        arc(Tag {
            id: format!("tag{}", self.name).as_str().into(),
            n: i64::try_from(self.step).unwrap(),
        })
    }

    fn make(&mut self, server: &Server) {
        self.step += 1;
        let n = i64::try_from(self.step).unwrap();
        let id = self.id("page");
        let sample_id = self.id("sample");
        let to = (self.pick(&ROOMS).to_owned(), n);
        let row = page(&id, &to);
        let sample = Sample {
            id: sample_id.as_str().into(),
            n,
        };
        let done = |done: Result<(), PersistError>| match done {
            Ok(()) => true,
            Err(error) => {
                assert!(
                    error.message.contains("not open") || error.message.contains("is closed"),
                    "{error}"
                );
                false
            }
        };
        let kind = self.draws.below(KINDS);
        if !matches!(kind, 0 | 1 | 15..) {
            self.last = None;
        }
        match kind {
            // Rooms.
            0 => {
                // Only a write that is refused leaves a room as it was.
                server.set(&room(&to.0)).unwrap();
            }
            1 => server.del(&room(&to.0)).unwrap(),
            // A page, at once, behind a shared row, or without waiting for the
            // room. It moves when it was in another room.
            2 | 3 => {
                if done(server.set(&row)) {
                    self.model.both(|known| {
                        known.pages.insert(id.clone(), to.clone());
                    });
                }
            }
            4 => {
                if done(server.set_batch_any([self.beside(), arc(row)])) {
                    self.model.both(|known| {
                        known.pages.insert(id.clone(), to.clone());
                    });
                }
            }
            5 => {
                if done(PendingWrites::capture(|| server.set(&row)).0) {
                    self.model.both(|known| {
                        known.pages.insert(id.clone(), to.clone());
                    });
                }
            }
            // For memory alone.
            6 => {
                if done(server.set_transient(&row)) {
                    self.model.memory.pages.insert(id, to);
                }
            }
            // Removals of a page.
            7 => {
                if let Some(known) = self.model.memory.pages.get(&id)
                    && done(server.del(&page(&id, known)))
                {
                    self.model.both(|known| drop(known.pages.remove(&id)));
                }
            }
            8 => {
                let place = self
                    .model
                    .memory
                    .pages
                    .get(&id)
                    .map(|(room, _)| room.clone());
                if let Some(place) = place
                    && let Some(room) = self.found_room(server, &place)
                    && done(room.del_by_id(Page::ENTITY_NAME_STATIC, &id))
                {
                    self.model.both(|known| drop(known.pages.remove(&id)));
                }
            }
            // A replacement in a room, which can bring a page from another one.
            9 => {
                if let Some(room) = self.found_room(server, &to.0)
                    && done(room.replace_batch_any([arc(row)], NOTHING))
                {
                    self.model.both(|known| {
                        known.pages.insert(id.clone(), to.clone());
                    });
                }
            }
            // Where a sample lives.
            10 | 11 => {
                let place = if self.draws.below(6) == 0 {
                    NOWHERE
                } else {
                    &to.0
                };
                let home = Home {
                    id: sample_id.as_str().into(),
                    room: place.into(),
                };
                if self.draws.below(2) == 0 {
                    server.set(&home).unwrap();
                } else {
                    // The route reads the home, so this is one call that
                    // writes the row and what routes it.
                    server.set_batch_any([arc(home), arc(sample)]).unwrap();
                    self.model.both(|known| {
                        known.samples.insert(sample_id.clone(), n);
                    });
                }
                self.model.both(|known| {
                    known.homes.insert(sample_id.clone(), place.to_owned());
                });
            }
            12 | 13 => {
                // A sample without a room is held, so none is refused, but by
                // a room that closes in this moment.
                let is_stored = kind == 12;
                let written = if is_stored {
                    server.set(&sample)
                } else {
                    server.set_transient(&sample)
                };
                if done(written) {
                    self.model.memory.samples.insert(sample_id.clone(), n);
                    if is_stored {
                        self.model.disk.samples.insert(sample_id, n);
                    }
                }
            }
            14 => {
                let removed = if self.draws.below(2) == 0 {
                    done(server.del(&sample))
                } else {
                    let place = self.model.memory.homes.get(&sample_id).cloned();
                    self.model.memory.samples.contains_key(&sample_id)
                        && place.is_some_and(|place| {
                            self.found_room(server, &place)
                                // Between two looks others can close the room,
                                // and then the sample is not in it.
                                .filter(|_| self.is_alone())
                                .is_some_and(|room| {
                                    done(room.del_by_id(Sample::ENTITY_NAME_STATIC, &sample_id))
                                })
                        })
                };
                if removed {
                    self.model
                        .both(|known| drop(known.samples.remove(&sample_id)));
                }
            }
            // A command of a user, and its undo.
            15 | 16 => {
                let tx = format!("{}-{}", self.name, self.step);
                let is_stored = self.model.memory == self.model.disk;
                let before = self.model.memory.clone();
                let ctx = command(server, "ann", &tx);
                let known = before.pages.get(&id).cloned();
                let (done, unstored) = server.operate(|| {
                    if kind == 16
                        && let Some(known) = &known
                    {
                        ctx.emit_del(&page(&id, known))
                    } else {
                        ctx.emit_set(&row)
                    }
                });
                unstored.wait().unwrap();
                self.last = None;
                if done.is_ok() {
                    self.model.both(|model| {
                        if kind == 16 && known.is_some() {
                            model.pages.remove(&id);
                        } else {
                            model.pages.insert(id.clone(), to.clone());
                        }
                    });
                    self.last = is_stored.then_some((tx, before));
                }
            }
            _ => {
                if let Some((transaction, before)) = self.last.take() {
                    let undo = UndoTransaction {
                        transaction_id: transaction,
                    };
                    let tx = format!("{}-undo-{}", self.name, self.step);
                    let (done, unstored) =
                        server.operate(|| undo.execute(command(server, "ann", &tx)));
                    unstored.wait().unwrap();
                    if done.is_ok() {
                        self.model.both(|known| known.clone_from(&before));
                    }
                }
            }
        }
    }

    fn is_alone(&self) -> bool {
        self.name.starts_with("alone")
    }

    /// The context of a room: as it is now, or one that this thread kept.
    fn found_room(&mut self, server: &Server, name: &str) -> Option<Server> {
        let key = PartitionKey::new(name);
        let kept = self
            .found
            .iter()
            .find(|room| room.partition_key() == Some(&key));
        if let Some(kept) = kept
            && self.draws.below(3) == 0
        {
            return Some(Arc::clone(kept));
        }
        let room = Arc::new(server.partition(&key)?);
        self.found.retain(|room| room.partition_key() != Some(&key));
        self.found.push(Arc::clone(&room));
        Some(room)
    }
}

/// One history. `threads` write at once in each of two runs of a server.
fn history(name: &str, seed: u64, threads: u64) {
    let (store, control, path) = held::open(&format!("partition-histories-{name}"), options());
    let mut store = Some(store);
    let draws: Vec<Draws> = (0..threads)
        .map(|thread| Draws::new(seed ^ (thread << 40)))
        .collect();
    let mut writers: Vec<Writer<'_>> = draws
        .iter()
        .enumerate()
        .map(|(thread, draws)| Writer {
            name: if threads == 1 {
                "alone".to_owned()
            } else {
                format!("t{thread}x")
            },
            draws,
            model: Model::default(),
            last: None,
            found: Vec::new(),
            step: 0,
        })
        .collect();
    for run in 0..3 {
        let open = store
            .take()
            .unwrap_or_else(|| held::open_again(&control, &path, options()));
        let (started, server) = serve(&open);
        let of_all = |of: fn(&Model) -> &Known, writers: &[Writer<'_>]| {
            let mut all: Vec<_> = writers
                .iter()
                .flat_map(|writer| of(&writer.model).shows())
                .collect();
            all.sort();
            all
        };
        let open_all = || {
            for name in ROOMS {
                server.set(&room(name)).unwrap();
            }
        };
        if run > 0 {
            // A start shows what is stored, in the rooms that it opens and in
            // those that open later.
            open_all();
            assert_eq!(
                shown(&server),
                of_all(|model| &model.disk, &writers),
                "seed {seed}, {threads} threads, after start {run}"
            );
        }
        if run == 2 {
            drop((started, server));
            held::close(open, &path);
            return;
        }
        for writer in &mut writers {
            writer.model.memory = writer.model.disk.clone();
        }
        let meet = Barrier::new(writers.len());
        std::thread::scope(|scope| {
            for writer in &mut writers {
                let (server, meet) = (&server, &meet);
                scope.spawn(move || {
                    for _ in 0..30 {
                        meet.wait();
                        writer.make(server);
                        if writer.is_alone() {
                            // Every step shows what the model has in the rooms
                            // that are open.
                            let open = server.partition_keys();
                            let mut rows = writer.model.memory.shows();
                            rows.retain(|(room, _, _)| {
                                open.contains(&PartitionKey::new(room.as_str()))
                            });
                            assert_eq!(
                                shown(server),
                                rows,
                                "seed {seed}, run {run}, step {}",
                                writer.step
                            );
                        }
                    }
                    writer.last = None;
                    writer.found.clear();
                });
            }
        });
        open_all();
        assert_eq!(
            shown(&server),
            of_all(|model| &model.memory, &writers),
            "seed {seed}, {threads} threads, run {run}"
        );
        open.flush().unwrap();
        drop((started, server));
        open.close().unwrap();
        drop(open);
    }
}

#[test]
fn rooms_that_open_and_close_show_every_row_that_names_them() {
    let rounds = number("MYKO_NODE_STORE_RACE_ROUNDS", 40);
    let seed = number("MYKO_NODE_STORE_RACE_SEED", 0x0b5e_55ed);
    let limit = LIMIT + Duration::from_millis(600) * u32::try_from(rounds).unwrap();
    // A thread that failed leaves the others waiting for it.
    held::spawn(move || {
        for round in 0..rounds {
            let seed = seed.wrapping_add(round.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            history(
                &format!("{seed}"),
                seed,
                [1, 4, 2][usize::try_from(round % 3).unwrap()],
            );
        }
    })
    .recv_timeout(limit)
    .expect("a history failed or did not end");
}
