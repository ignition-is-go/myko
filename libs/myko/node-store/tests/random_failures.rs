//! A disk that fails at random, in commits before and after they land, in
//! reads and in reopens. Every accepted write reaches the disk once and in
//! order.
//!
//! `MYKO_NODE_STORE_FAILURE_RUNS` sets how many runs are made.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

mod common;

use std::{
    collections::BTreeSet,
    num::NonZeroU64,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use common::{
    Change,
    faults::{self, Draws, Faults},
    held::{LIMIT, titled},
};
use myko::wire::{MEvent, MEventType};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::DurableStore as _;

const RUNS_ENV: &str = "MYKO_NODE_STORE_FAILURE_RUNS";
const ROWS: u64 = 7;

/// Waits until nothing waits, and asks nothing of the store.
fn until_stored(store: &NodeStore) {
    let deadline = Instant::now() + LIMIT;
    loop {
        let status = store.status();
        if status.pending == 0 && status.failure.is_none() {
            return;
        }
        assert!(Instant::now() < deadline, "{status:?}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_disk_that_fails_at_random_gets_every_write_once_and_in_order() {
    let runs: u64 = std::env::var(RUNS_ENV).map_or(12, |runs| runs.parse().unwrap());
    let draws = Draws::new(4242);
    let (mut accepted, mut refused, mut failed) = (0_usize, 0_u64, 0);
    for run in 0..runs {
        let folder = common::folder("random-failures");
        let faults = Faults::new(run);
        let max_pending = (run % 4 == 3)
            .then(|| NonZeroU64::new(1 + draws.below(30)))
            .flatten();
        let options = StoreOptions {
            max_pending,
            retry_delay: Duration::from_millis(1 + draws.below(4)),
            ..StoreOptions::default()
        };
        let store = faults::open(&folder, &faults, options);
        let persister = store.persister();
        let mut expected: Vec<Change> = Vec::new();
        let mut present = BTreeSet::new();
        let begin = || {
            faults.commits.store(draws.below(250), Ordering::SeqCst);
            faults.landed.store(draws.below(150), Ordering::SeqCst);
            faults.reads.store(draws.below(600), Ordering::SeqCst);
            faults.reopens.store(draws.below(300), Ordering::SeqCst);
        };
        begin();
        for number in 0..300 + draws.below(300) {
            let id = format!("row{}", draws.below(ROWS));
            let title = format!("{run}-{number}");
            let removes = draws.below(5) == 0;
            let event = if removes {
                MEvent {
                    change_type: MEventType::DEL,
                    ..titled(&id, "")
                }
            } else {
                titled(&id, &title)
            };
            match persister.persist(event) {
                // A removal of a row that is not there changes nothing.
                Ok(()) if removes => {
                    if present.remove(&id) {
                        expected.push((id, None));
                    }
                }
                Ok(()) => {
                    present.insert(id.clone());
                    expected.push((id, Some(title)));
                }
                Err(error) => {
                    assert!(
                        max_pending.is_some() && error.message.contains("writes wait"),
                        "run {run}: {error}"
                    );
                    refused += 1;
                }
            }
            match draws.below(40) {
                // It fails when a try does. The writes wait on.
                0 => drop(persister.flush()),
                1 => std::thread::sleep(Duration::from_millis(draws.below(6))),
                2 => begin(),
                3 => faults.end(),
                _ => {}
            }
        }
        if run % 2 == 0 {
            // The disk is back, and the store finds out by itself.
            faults.end();
            until_stored(&store);
        }
        // On the other runs the disk still fails while the store closes.
        store.close().unwrap();
        drop(store);
        let stored = common::changes_on_disk(&folder);
        let differs = stored
            .iter()
            .zip(&expected)
            .position(|(stored, accepted)| stored != accepted);
        assert_eq!(
            (stored.len(), differs),
            (expected.len(), None),
            "run {run}: the disk and what was accepted differ"
        );
        assert_eq!(
            common::collisions_on_disk(&folder),
            Vec::<String>::new(),
            "run {run}"
        );
        common::assert_all_stand(&folder);
        accepted += stored.len();
        failed += faults.failed.load(Ordering::SeqCst);
        std::fs::remove_dir_all(&folder).unwrap();
    }
    println!(
        "{runs} runs, {accepted} changes stored once and in order, {refused} writes refused at \
         the pending limit, {failed} failures of the disk"
    );
    assert!(failed > runs, "too few failures: {failed}");
}
