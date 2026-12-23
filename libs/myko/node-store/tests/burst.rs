//! How fast a burst of new rows is taken in and made durable.
//!
//! Run it by name, in a release build, and read what it prints:
//!
//! ```sh
//! cargo test --release -p myko-node-store --test burst -- --ignored --nocapture
//! ```
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::as_conversions
)]

mod common;

use std::{sync::Arc, time::Instant};

use common::note::StoreNote;
use myko_node_store::NodeStore;
use myko_server::MykoServer;

const ROWS_ENV: &str = "MYKO_NODE_STORE_BURST_ROWS";

fn note(row: u64, body: &str) -> StoreNote {
    StoreNote {
        id: format!("burst-{row}").as_str().into(),
        title: format!("row {row}"),
        body: body.into(),
        rank: i64::try_from(row).unwrap(),
    }
}

fn load_average() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "not available".to_owned(),
        |text| text.split(' ').take(3).collect::<Vec<_>>().join(" "),
    )
}

#[test]
#[ignore = "a measurement, run by name"]
fn a_burst_of_new_rows() {
    let rows: u64 = std::env::var(ROWS_ENV).map_or(10_000, |rows| rows.parse().expect("a count"));
    let folder = common::folder("burst");
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let ctx = server.ctx();
    // About 300 bytes a row, as the measured durable rows are.
    let body = "x".repeat(220);
    println!("load average before: {}", load_average());

    let measure = |what: &str, body: &str| {
        let before = store.status().unwrap();
        let started = Instant::now();
        for row in 0..rows {
            ctx.set(&note(row, body)).unwrap();
        }
        let accepted = started.elapsed();
        store.flush().unwrap();
        let flushed = started.elapsed();
        let after = store.status().unwrap();
        let entries = after.entries - before.entries;
        let commits = after.commits - before.commits;
        println!(
            "{what}: {rows} rows accepted in {:.1} ms, durable after {:.1} ms ({:.0} rows a \
             second). {entries} entries in {commits} commits. The node's thread spent {:.1} ms \
             building entries and {:.1} ms waiting for the disk.",
            accepted.as_secs_f64() * 1e3,
            flushed.as_secs_f64() * 1e3,
            rows as f64 / flushed.as_secs_f64(),
            after.writing.saturating_sub(before.writing).as_secs_f64() * 1e3,
            after
                .committing
                .saturating_sub(before.committing)
                .as_secs_f64()
                * 1e3,
        );
        entries
    };
    assert_eq!(measure("new rows", &body), rows);
    assert_eq!(measure("the same rows again", &body), 0);
    assert_eq!(measure("one field of each row", "changed"), rows);
    println!("load average after: {}", load_average());

    drop(server);
    store.close().unwrap();
    drop(store);
    let size = std::fs::metadata(folder.join("journal.redb"))
        .unwrap()
        .len();
    let started = Instant::now();
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let opened = started.elapsed();
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    println!(
        "restart: a journal of {size} bytes and {} entries opened in {:.1} ms, and the server \
         was loaded after {:.1} ms",
        store.status().unwrap().head.unwrap().number.get(),
        opened.as_secs_f64() * 1e3,
        started.elapsed().as_secs_f64() * 1e3,
    );
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}
