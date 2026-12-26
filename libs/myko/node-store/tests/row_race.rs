//! Threads that write the same few rows at the same moment, in every way that
//! a server takes a write: events of no command, commands, batches, removals
//! with a cascade, a removal by id, a plain set by the server and an undo. The
//! rule: a start shows each row as memory had it.
//!
//! The second test is one race alone: a removal by id of a row that is not
//! there, beside a set of that row.
//!
//! Both are short in a normal run. `MYKO_NODE_STORE_RACE_ROUNDS`,
//! `MYKO_NODE_STORE_RACE_PAIRS` and `MYKO_NODE_STORE_RACE_SEED` make them
//! longer or others.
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
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use common::{
    edited::{EditedRow, EditedRowId},
    faults::Draws,
    held::{self, LIMIT, spawn},
    user::command,
};
use myko::{
    command::CommandHandler as _,
    entities::undo::UndoTransaction,
    prelude::*,
    server::MykoServerContext,
    wire::{MEvent, MEventType},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use part::{Part, PartId};
use whole::{Whole, WholeId};

mod whole {
    use myko::prelude::*;

    #[myko_item]
    pub struct Whole {
        pub n: i64,
    }
}

mod part {
    use myko::prelude::*;

    use super::whole::{Whole, WholeId};

    #[myko_item]
    pub struct Part {
        #[belongs_to(Whole)]
        pub whole_id: WholeId,
        pub n: i64,
    }
}

fn serve(store: &Arc<NodeStore>) -> (MykoServer, Arc<MykoServerContext>) {
    let started = MykoServer::builder().with_store(store.clone()).build();
    started.load_store().unwrap();
    let server = Arc::new(started.ctx());
    (started, server)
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

const ROWS: [&str; 3] = ["a", "b", "c"];
const WHOLES: [&str; 2] = ["wa", "wb"];
const PARTS: [&str; 3] = ["pa", "pb", "pc"];

/// Every row as the server shows it.
fn shown(server: &MykoServerContext) -> BTreeMap<String, Option<String>> {
    let mut all = BTreeMap::new();
    for id in ROWS {
        let row = server.entity_snapshot::<EditedRow>(&EditedRowId::from(id));
        all.insert(format!("row {id}"), row.map(|row| row.value.to_string()));
    }
    for id in WHOLES {
        let row = server.entity_snapshot::<Whole>(&WholeId::from(id));
        all.insert(format!("whole {id}"), row.map(|row| row.n.to_string()));
    }
    for id in PARTS {
        let row = server.entity_snapshot::<Part>(&PartId::from(id));
        all.insert(
            format!("part {id}"),
            row.map(|row| format!("{} of {}", row.n, row.whole_id.0)),
        );
    }
    all
}

fn row(id: &str, value: i64) -> EditedRow {
    EditedRow {
        value,
        id: id.into(),
    }
}

fn options(round: u64) -> StoreOptions {
    StoreOptions {
        retry_delay: Duration::from_millis(5),
        flush_limit: Some(Duration::from_secs(60)),
        gap: Duration::from_millis([0, 5, 1][usize::try_from(round % 3).unwrap()]),
        ..StoreOptions::default()
    }
}

#[test]
fn writers_of_one_row_leave_on_the_disk_what_memory_shows() {
    ends(race, number("MYKO_NODE_STORE_RACE_ROUNDS", 40));
}

fn race(rounds: u64) {
    let seed = number("MYKO_NODE_STORE_RACE_SEED", 0x5eed_0f0e);
    let mut differ = Vec::new();
    for round in 0..rounds {
        let options = options(round);
        // Few values, so that many writes change nothing.
        let few = round % 4 == 3;
        let (store, control, path) = held::open(&format!("row-race-{round}"), options);
        let (started, server) = serve(&store);
        let next = AtomicU64::new(1);
        let meet = Barrier::new(4);
        std::thread::scope(|scope| {
            for thread in 0..4_u64 {
                let (server, next, meet) = (&server, &next, &meet);
                scope.spawn(move || {
                    let draws = Draws::new(seed ^ (round << 8) ^ thread);
                    let below = |bound: u64| usize::try_from(draws.below(bound)).unwrap();
                    for step in 0..40_usize {
                        // All write the same row at the same moment.
                        let id = ROWS[step % 3];
                        meet.wait();
                        let value = i64::try_from(next.fetch_add(1, Ordering::SeqCst)).unwrap();
                        let value = if few { value % 3 } else { value };
                        let tx = format!("r{round}t{thread}s{step}");
                        let user = ["ann", "ben"][usize::try_from(thread % 2).unwrap()];
                        match draws.below(14) {
                            0 => {
                                // No command and no user, as a device's value.
                                let event =
                                    MEvent::from_item(&row(id, value), MEventType::SET, "device");
                                server.apply_event(event).unwrap();
                            }
                            1 => {
                                let event =
                                    MEvent::from_item(&row(id, value), MEventType::DEL, "device");
                                server.apply_event(event).unwrap();
                            }
                            2 => drop(server.del_by_id("EditedRow", id)),
                            3 => server.set(&row(id, value)).unwrap(),
                            4 => {
                                // A removal with a cascade, of no command.
                                let whole = Whole {
                                    id: WHOLES[below(2)].into(),
                                    n: value,
                                };
                                let event = MEvent::from_item(&whole, MEventType::DEL, "device");
                                server.apply_event(event).unwrap();
                            }
                            5 => {
                                let ctx = command(server, user, &tx);
                                let of = format!("r{round}t{}s{}", below(4), below(40));
                                let undo = UndoTransaction { transaction_id: of };
                                drop(undo.execute(ctx));
                            }
                            kind => {
                                let ctx = command(server, user, &tx);
                                let ((), unstored) = server.operate(|| {
                                    match kind {
                                        6 => ctx.emit_set(&row(id, value)).unwrap(),
                                        7 => ctx.emit_del(&row(id, value)).unwrap(),
                                        8 => {
                                            let all = ROWS.map(|id| row(id, value));
                                            ctx.emit_set_batch(&all).unwrap();
                                        }
                                        9 => {
                                            ctx.emit_set(&row(id, value)).unwrap();
                                            ctx.emit_set(&row(id, -value)).unwrap();
                                        }
                                        10 => {
                                            let other = ROWS[below(3)];
                                            ctx.emit_set(&row(other, value)).unwrap();
                                            ctx.emit_del(&row(id, value)).unwrap();
                                        }
                                        11 => {
                                            let whole = Whole {
                                                id: WHOLES[below(2)].into(),
                                                n: value,
                                            };
                                            ctx.emit_set(&whole).unwrap();
                                        }
                                        12 => {
                                            let whole = Whole {
                                                id: WHOLES[below(2)].into(),
                                                n: value,
                                            };
                                            ctx.emit_del(&whole).unwrap();
                                        }
                                        _ => {
                                            let part = Part {
                                                id: PARTS[below(3)].into(),
                                                whole_id: WHOLES[below(2)].into(),
                                                n: value,
                                            };
                                            ctx.emit_set(&part).unwrap();
                                        }
                                    }
                                    drop(ctx);
                                });
                                if draws.below(2) == 0 {
                                    unstored.wait().unwrap();
                                } else {
                                    unstored.when_stored(drop);
                                }
                            }
                        }
                    }
                });
            }
        });
        store.flush().unwrap();
        let memory = shown(&server);
        drop((started, server));
        store.close().unwrap();
        drop(store);
        let again = held::open_again(&control, &path, options);
        let (restarted, after) = serve(&again);
        let disk = shown(&after);
        if disk != memory {
            let rows: Vec<_> = memory
                .iter()
                .filter(|(id, value)| disk.get(*id) != Some(*value))
                .map(|(id, value)| (id.clone(), value.clone(), disk.get(id).cloned().flatten()))
                .collect();
            differ.push((round, rows));
        }
        drop((restarted, after));
        held::close(again, &path);
    }
    assert!(
        differ.is_empty(),
        "seed {seed}, {} of {rounds} rounds, (round, [(row, memory, disk)]): {:?}",
        differ.len(),
        &differ[..differ.len().min(8)]
    );
}

/// One thread removes a row by its id while another one sets it. The row was
/// not there before.
#[test]
fn a_removal_by_id_beside_a_set_leaves_on_the_disk_what_memory_shows() {
    ends(remove_and_set, number("MYKO_NODE_STORE_RACE_PAIRS", 4000));
}

fn remove_and_set(pairs: u64) {
    let options = options(0);
    let (store, control, path) = held::open("row-race-removal", options);
    let (started, server) = serve(&store);
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        let (server, barrier) = (&server, &barrier);
        scope.spawn(move || {
            for pair in 0..pairs {
                let id = format!("x{pair}");
                barrier.wait();
                // Some pairs start the removal a little later.
                for _ in 0..(pair % 7) * 40 {
                    std::hint::spin_loop();
                }
                drop(server.del_by_id("EditedRow", &id));
            }
        });
        scope.spawn(move || {
            for pair in 0..pairs {
                let id = format!("x{pair}");
                barrier.wait();
                server.set(&row(&id, 1)).unwrap();
            }
        });
    });
    store.flush().unwrap();
    let is_there = |server: &MykoServerContext, pair: u64| {
        let id = format!("x{pair}");
        server
            .entity_snapshot::<EditedRow>(&EditedRowId::from(id.as_str()))
            .is_some()
    };
    let memory: Vec<bool> = (0..pairs).map(|pair| is_there(&server, pair)).collect();
    drop((started, server));
    store.close().unwrap();
    drop(store);
    let again = held::open_again(&control, &path, options);
    let (restarted, after) = serve(&again);
    let mut back = Vec::new();
    let mut gone = Vec::new();
    for pair in 0..pairs {
        let (before, now) = (
            memory[usize::try_from(pair).unwrap()],
            is_there(&after, pair),
        );
        if !before && now {
            back.push(pair);
        }
        if before && !now {
            gone.push(pair);
        }
    }
    drop((restarted, after));
    held::close(again, &path);
    assert!(
        back.is_empty() && gone.is_empty(),
        "back after a start: {:?}, gone after a start: {:?}",
        &back[..back.len().min(5)],
        &gone[..gone.len().min(5)]
    );
}
