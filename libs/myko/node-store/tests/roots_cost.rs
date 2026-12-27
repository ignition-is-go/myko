//! What a store with many shared roots costs: a start goes with its entries,
//! and a call of `receive` with what it is handed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::as_conversions,
    clippy::indexing_slicing
)]

mod common;
mod outside;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use myko::prelude::*;
use myko_node_store::NodeStore;
use myko_permissions as _;
use myko_server::MykoServer;
use outside::{Peer, Site, accepted, draft, plan, step};

/// A server with `roots` plans, and `below` steps in each. A command writes
/// the steps of one plan.
fn with_roots(name: &str, roots: usize, below: usize) -> Site {
    let site = Site::new(name);
    let plans: Vec<_> = (0..roots).collect();
    for some in plans.chunks(1000) {
        site.run("ann", &format!("plans-{}", some[0]), |run| {
            let rows = some.iter().map(|at| Arc::new(plan(&format!("p{at}"), "n")));
            let rows = rows.map(|row| row as Arc<dyn AnyItem>);
            run.emit_set_any_batch(rows).unwrap();
        });
    }
    let steps: Vec<_> = (0..below).collect();
    for at in 0..roots {
        for some in steps.chunks(1000) {
            site.run("ann", &format!("steps-{at}-{}", some[0]), |run| {
                let rows = some
                    .iter()
                    .map(|turn| step(&format!("s{turn}-{at}"), &format!("p{at}"), "n"));
                let rows = rows.map(|row| Arc::new(row) as Arc<dyn AnyItem>);
                run.emit_set_any_batch(rows).unwrap();
            });
        }
        if at % 10 == 0 {
            site.flush();
        }
    }
    site.flush();
    site
}

/// What the process has in memory, in MiB.
fn memory() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with("VmRSS"));
    let size = line.and_then(|line| line.split_whitespace().nth(1));
    size.unwrap().parse::<u64>().unwrap() / 1024
}

/// The middle one of the times of `work`.
fn median(times: usize, mut work: impl FnMut()) -> Duration {
    let mut all: Vec<_> = (0..times)
        .map(|_| {
            let begun = Instant::now();
            work();
            begun.elapsed()
        })
        .collect();
    all.sort_unstable();
    all[times / 2]
}

/// What a call with one change of a peer takes, and one with garbage.
fn receives(name: &str, roots: usize) -> (Duration, Duration) {
    let mut site = with_roots(name, roots, 0);
    let root = site.root_of("Plan", "p0");
    let mut peer = Peer::new(41);
    peer.is_let_in(&mut site, &[root]);
    peer.row(root, "Plan", "p0", "first", &[]);
    // The first one brings what opens the chain.
    site.receive(peer.entries());
    let mut more: Vec<_> = (0..101)
        .map(|at| peer.row(root, "Plan", "p0", &format!("m{at}"), &[]))
        .collect();
    more.reverse();
    let change = median(101, || accepted(&site.receive(vec![more.pop().unwrap()])));
    let garbage = median(101, || {
        site.receive(vec![vec![1, 2, 3]]);
    });
    (change, garbage)
}

#[test]
fn a_call_of_receive_does_not_go_with_the_roots() {
    let (few, _) = receives("rc-few", 5);
    let (many, _) = receives("rc-many", 500);
    // A hundred times the roots.
    assert!(
        many < few.saturating_mul(10),
        "{few:?} beside 5 roots, {many:?} beside 500"
    );
}

#[test]
#[ignore = "a measurement"]
fn measure_receive() {
    for roots in [10, 1000, 4000] {
        let (change, garbage) = receives("rc-receive", roots);
        println!("receive beside {roots} roots: one change {change:?}, garbage {garbage:?}");
    }
}

#[test]
#[ignore = "a measurement"]
fn measure_start() {
    let sizes =
        std::env::var("MYKO_NODE_STORE_COST").unwrap_or_else(|_| "250x0,2000x0,20000x0".into());
    for size in sizes.split(',') {
        let (roots, below) = size.split_once('x').unwrap();
        let (roots, below) = (roots.parse().unwrap(), below.parse().unwrap());
        let begun = Instant::now();
        let mut site = with_roots("rc-start", roots, below);
        let wrote = begun.elapsed();
        let entries = site.store().status().entries;
        let full = memory();
        site.stop();
        let stopped = memory();
        let begun = Instant::now();
        site.start();
        println!(
            "start with {roots} roots and {below} rows below each: {entries} entries, written in \
             {wrote:?}, started in {:?}. Memory in MiB: {full} at the end of the writes, \
             {stopped} stopped, {} started",
            begun.elapsed(),
            memory()
        );
    }
}

/// The same number of entries, all under the private root.
#[test]
#[ignore = "a measurement"]
fn measure_start_without_roots() {
    let rows: usize =
        std::env::var("MYKO_NODE_STORE_COST").map_or(1_000_000, |n| n.parse().unwrap());
    let mut site = Site::new("rc-private");
    for some in (0..rows).collect::<Vec<_>>().chunks(1000) {
        site.run("ann", &format!("t{}", some[0]), |run| {
            let rows = some.iter().map(|at| draft(&format!("d{at}"), "n"));
            let rows = rows.map(|row| Arc::new(row) as Arc<dyn AnyItem>);
            run.emit_set_any_batch(rows).unwrap();
        });
    }
    site.flush();
    let entries = site.store().status().entries;
    let full = memory();
    site.stop();
    let stopped = memory();
    let begun = Instant::now();
    site.start();
    println!(
        "start without roots: {entries} entries, started in {:?}. Memory in MiB: {full} at the end \
         of the writes, {stopped} stopped, {} started",
        begun.elapsed(),
        memory()
    );
}

/// The first run writes the store at `MYKO_NODE_STORE_COST_AT`, and each later
/// one starts it, so what a start needs is all that the process has.
#[test]
#[ignore = "a measurement"]
fn measure_start_from_a_disk() {
    let folder = std::env::var("MYKO_NODE_STORE_COST_AT").expect("a folder for the store");
    let folder = std::path::Path::new(&folder);
    let is_there = folder.exists();
    let begun = Instant::now();
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let opened = begun.elapsed();
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let started = begun.elapsed();
    if is_there {
        println!(
            "start from a disk: opened in {opened:?}, loaded after {started:?}, {} rows, {} MiB",
            server
                .registry
                .get("Step")
                .map_or(0, |rows| rows.snapshot().len()),
            memory()
        );
        store.close().unwrap();
        return;
    }
    let size = std::env::var("MYKO_NODE_STORE_COST").unwrap_or_else(|_| "1000x999".into());
    let (roots, below) = size.split_once('x').unwrap();
    let (roots, below): (usize, usize) = (roots.parse().unwrap(), below.parse().unwrap());
    let ctx = Arc::new(server.ctx());
    for at in 0..roots {
        let run = common::user::command(&ctx, "ann", &format!("plan-{at}"));
        let above: Arc<dyn AnyItem> = Arc::new(plan(&format!("p{at}"), "n"));
        let rows = (0..below).map(|turn| step(&format!("s{turn}-{at}"), &format!("p{at}"), "n"));
        let rows = rows.map(|row| Arc::new(row) as Arc<dyn AnyItem>);
        run.emit_set_any_batch(std::iter::once(above).chain(rows))
            .unwrap();
        drop(run);
        if at % 10 == 9 {
            store.flush().unwrap();
        }
    }
    store.close().unwrap();
}
