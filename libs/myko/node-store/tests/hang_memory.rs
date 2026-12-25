//! Memory while the disk hangs and values keep coming that nobody waits for.
//!
//! `MYKO_NODE_STORE_HANG_SECONDS` sets how long the disk hangs, and
//! `MYKO_NODE_STORE_HANG_RATE` how many values come in a second.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::print_stdout,
    clippy::indexing_slicing
)]

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::{
    held::{LIMIT, Release, open, spawn},
    user::command,
};
use edited::{NamedRow, NamedRowId};
use item::MeterRow;
use myko::{
    command::CommandHandler as _,
    entities::undo::UndoTransaction,
    prelude::*,
    server::{HistoryEntityKey, Operation},
    wire::{MEvent, MEventType, QueryWindow},
};
use myko_node_store::StoreOptions;
use myko_server::{DurableStore as _, MykoServer};

mod item {
    use myko::prelude::*;

    /// A live value.
    #[myko_item]
    pub struct MeterRow {
        pub level: u64,
        pub text: String,
    }
}

mod edited {
    use myko::prelude::*;

    /// What a user edits.
    #[myko_item(undoable)]
    pub struct NamedRow {
        pub value: i64,
    }
}

const ROWS: u64 = 500;
/// An unoptimized build signs so slowly that more only adds backlog.
const RATE: u64 = if cfg!(debug_assertions) { 500 } else { 5000 };

fn number(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |set| set.parse().unwrap())
}

/// Bytes of memory of this process.
fn resident() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with("VmRSS:"));
    let kib = line.unwrap().split_whitespace().nth(1).unwrap();
    kib.parse::<u64>().unwrap() * 1024
}

fn meter(number: u64) -> MeterRow {
    MeterRow {
        id: format!("m{}", number % ROWS).as_str().into(),
        level: number,
        text: "x".repeat(200),
    }
}

#[test]
fn values_that_nobody_waits_for_take_no_more_memory_the_longer_the_disk_hangs() {
    let hang = Duration::from_secs(number("MYKO_NODE_STORE_HANG_SECONDS", 6));
    let rate = number("MYKO_NODE_STORE_HANG_RATE", RATE);
    let late = Duration::from_secs(1);
    let options = StoreOptions {
        flush_limit: Some(late),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("hang-memory", options);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let context = Arc::new(server.ctx());
    let persister = store.persister();
    let edit = |tx: &str, id: &str, value: i64| {
        let ann = command(&context, "ann", tx);
        let id = id.into();
        let (written, unstored) = Operation::run(|| ann.emit_set(&NamedRow { id, value }));
        written.unwrap();
        unstored
    };
    edit("t0", "n0", 1).wait().unwrap();
    let before = control.committed();

    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    let (began, mut sent, mut edits) = (Instant::now(), 0, 0_i64);
    // Memory once the disk is late, and the most after that.
    let (mut first, mut most, mut told) = (None, 0, Instant::now());
    while began.elapsed() < hang {
        let due = u64::try_from(began.elapsed().as_millis()).unwrap() * rate / 1000;
        for number in sent..due {
            let event = MEvent::from_item(&meter(number), MEventType::SET, "sender");
            persister.persist(event).unwrap();
        }
        sent = due;
        if began.elapsed() > Duration::from_millis(200) * u32::try_from(edits + 1).unwrap() {
            edits += 1;
            // Its answer fails: the disk is late. The change stays.
            drop(edit(&format!("t{edits}"), "n1", edits));
        }
        if began.elapsed() > late * 2 {
            let now = resident();
            first.get_or_insert(now);
            most = most.max(now);
            if told.elapsed() > Duration::from_secs(30) {
                told = Instant::now();
                println!(
                    "after {:?}: {} MB resident, {sent} values",
                    began.elapsed(),
                    now >> 20
                );
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let first = first.expect("the hang is longer than the disk is late");
    println!(
        "{hang:?} at {rate} a second, {sent} values and {edits} edits: {} MB once it was late, {} \
         MB at most after that",
        first >> 20,
        most >> 20
    );
    assert!(most < first + (64 << 20), "{first} bytes grew to {most}");

    drop(release);
    let flushed = Arc::clone(&store);
    spawn(move || flushed.flush())
        .recv_timeout(LIMIT)
        .unwrap()
        .unwrap();
    let stored = u64::try_from(control.committed() - before).unwrap();
    // What came before the disk was late, and the last of each row.
    assert!(stored < rate * 2 * late.as_secs() + ROWS * 2 + 4 * edits.unsigned_abs());

    // The last value of each row, and every edit of the user in order.
    let history = store.history().unwrap();
    let events = |kind: &str, id: &str| {
        let window = QueryWindow {
            offset: 0,
            limit: usize::MAX,
        };
        let key = HistoryEntityKey::new(kind, id);
        history.entity_history_page(&key, &window).unwrap().events
    };
    for number in sent - ROWS..sent {
        let events = events(MeterRow::ENTITY_NAME_STATIC, &meter(number).id.0);
        let level = events.first().unwrap().event.item.get("level").cloned();
        assert_eq!(level, Some(number.into()));
    }
    let values: Vec<_> = events(NamedRow::ENTITY_NAME_STATIC, "n1")
        .iter()
        .rev()
        .map(|event| event.event.item["value"].as_i64().unwrap())
        .collect();
    assert_eq!(values, (1..=edits).collect::<Vec<_>>());
    let undone = UndoTransaction {
        transaction_id: format!("t{edits}").into(),
    }
    .execute(command(&context, "ann", "u1"));
    undone.unwrap();
    let id = NamedRowId::from(Arc::<str>::from("n1"));
    let value = context.entity_snapshot::<NamedRow>(&id).unwrap().value;
    assert_eq!(value, edits - 1);

    drop((server, context, persister, history));
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}
