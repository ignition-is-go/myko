//! How long the writers in partitions wait for an undo that removes a shared
//! row, which holds all of them. A measurement, so it runs only when asked for.
#![allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::cast_precision_loss,
    clippy::as_conversions,
    clippy::too_many_lines
)]

#[path = "common/mod.rs"]
mod support;
use support::user;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use myko::{
    command::CommandHandler as _,
    entities::undo::UndoTransaction,
    prelude::EventPublishing as _,
    server::{PartitionKey, PartitionSchema},
};
use myko_node_store::NodeStore;
use myko_server::MykoServer;

mod room {
    use myko::prelude::*;
    #[myko_item]
    pub struct PauseRoom {}
}
mod owner {
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct PauseOwner {}
}
mod row {
    use super::{PauseOwner, PauseOwnerId};
    use myko::prelude::*;
    use std::sync::Arc;
    #[myko_item(undoable)]
    pub struct PauseRow {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        #[belongs_to(PauseOwner)]
        pub owner_id: PauseOwnerId,
        pub value: u64,
    }
}
use owner::*;
use room::*;
use row::*;

const UNDOS: usize = 40;
const TICK: Duration = Duration::from_micros(16_667);

fn percentile(sorted: &[Duration], part: f64) -> f64 {
    let last = sorted.len().saturating_sub(1);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "an index"
    )]
    let at = (last as f64 * part) as usize;
    sorted
        .get(at)
        .map_or(0.0, |found| found.as_secs_f64() * 1e3)
}

/// `rows` in each of `rooms` partitions, and `entries` more in the journal.
fn measure(rooms: usize, rows: usize, owners: usize, entries: usize) {
    let folder = support::folder(&format!("pause-{rooms}-{rows}-{owners}-{entries}"));
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let schema = PartitionSchema::new().lifecycle::<PauseRoom>();
    let server = Arc::new(server.ctx().with_partitions(schema));
    server.set(&PauseOwner { id: "own".into() }).unwrap();
    let live = |room: usize, row: usize, value: u64| PauseRow {
        id: format!("{room}-{row}").into(),
        room_id: format!("r{room}").into(),
        owner_id: "own".into(),
        value,
    };
    for room in 0..rooms {
        let id = format!("r{room}").as_str().into();
        server.set(&PauseRoom { id }).unwrap();
        for row in 0..rows {
            server.set(&live(room, row, 0)).unwrap();
        }
    }
    for entry in 0..entries {
        server.set(&live(0, 0, entry as u64)).unwrap();
        if entry % 5_000 == 0 {
            store.flush().unwrap();
        }
    }
    server.settle();
    store.flush().unwrap();
    let is_done = Arc::new(AtomicBool::new(false));
    // When a write began, and how long it took.
    let took = Arc::new(Mutex::new(Vec::<(Instant, Duration)>::new()));
    let threads: Vec<_> = (0..rooms)
        .map(|room| {
            let (server, is_done, all) = (server.clone(), is_done.clone(), took.clone());
            std::thread::spawn(move || {
                let key = PartitionKey::new(format!("r{room}").as_str());
                let context = server.partition(&key).unwrap();
                std::thread::sleep(TICK * u32::try_from(room).unwrap() / 50);
                let mut next = Instant::now();
                let mut own = Vec::new();
                for value in 1.. {
                    if is_done.load(Ordering::Relaxed) {
                        break;
                    }
                    let row = live(room, 0, value);
                    let began = Instant::now();
                    context.set(&row).unwrap();
                    own.push((began, began.elapsed()));
                    next += TICK;
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
                all.lock().unwrap().extend(own);
            })
        })
        .collect();
    let mut undos = Vec::new();
    for undo in 0..UNDOS {
        std::thread::sleep(Duration::from_millis(50));
        let tx = format!("make-{undo}");
        let make = user::command(&server, "alice", &tx);
        for owner in 0..owners {
            let id = format!("o{undo}-{owner}").into();
            make.emit_set(&PauseOwner { id }).unwrap();
        }
        drop(make);
        server.settle();
        store.flush().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let began = Instant::now();
        let undone = UndoTransaction { transaction_id: tx }
            .execute(user::command(&server, "alice", &format!("undo-{undo}")))
            .unwrap();
        assert_eq!(undone.events_applied, owners);
        undos.push((began, began.elapsed()));
    }
    is_done.store(true, Ordering::Relaxed);
    for thread in threads {
        thread.join().unwrap();
    }
    let writes = std::mem::take(&mut *took.lock().unwrap());
    // The longest wait beside each undo, and all writes beside none.
    let is_beside = |(at, took): &(Instant, Duration), (began, lasted): &(Instant, Duration)| {
        *at < *began + *lasted && *at + *took > *began
    };
    let mut longest: Vec<_> = undos
        .iter()
        .map(|undo| {
            let beside = writes.iter().filter(|write| is_beside(write, undo));
            beside.map(|write| write.1).max().unwrap_or_default()
        })
        .collect();
    longest.sort();
    let mut alone: Vec<_> = writes
        .iter()
        .filter(|write| !undos.iter().any(|undo| is_beside(write, undo)))
        .map(|write| write.1)
        .collect();
    alone.sort();
    let mut lasted: Vec<_> = undos.iter().map(|undo| undo.1).collect();
    lasted.sort();
    println!(
        "PAUSE rooms={rooms} rows_each={rows} undo_of={owners} journal+={entries}: longest wait \
         beside an undo p50={:.2} p90={:.2} max={:.2} ms; a write beside none p50={:.3} p99={:.2} \
         max={:.2} ms; the undo p50={:.1} ms",
        percentile(&longest, 0.5),
        percentile(&longest, 0.9),
        percentile(&longest, 1.0),
        percentile(&alone, 0.5),
        percentile(&alone, 0.99),
        percentile(&alone, 1.0),
        percentile(&lasted, 0.5),
    );
    server.settle();
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
#[ignore = "a measurement"]
fn the_pause_of_an_undo() {
    for rooms in [1, 10, 50] {
        for owners in [1, 400] {
            measure(rooms, 20, owners, 0);
        }
    }
    // What it does and does not grow with.
    measure(10, 20, 1, 100_000);
    measure(10, 2_000, 1, 0);
    measure(10, 20_000, 1, 0);
}
