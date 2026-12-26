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
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use common::{
    Change,
    faults::{self, Draws, Faults},
    held::{LIMIT, titled},
};
use myko::{
    server::{NotStored, Operation},
    wire::{MEvent, MEventType},
};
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

fn assert_same(run: u64, stored: &[Change], accepted: &[Change]) {
    let differs = stored
        .iter()
        .zip(accepted)
        .position(|(stored, accepted)| stored != accepted);
    assert_eq!(
        (stored.len(), differs),
        (accepted.len(), None),
        "run {run}: the disk and what was accepted differ"
    );
}

fn removed(id: &str) -> MEvent {
    MEvent {
        change_type: MEventType::DEL,
        ..titled(id, "")
    }
}

/// How many callers were told that their write is stored. Nobody is told that
/// one was refused.
fn told_stored(run: u64, told: Vec<(String, Result<(), NotStored>)>) -> usize {
    let mut answered = 0;
    for (title, stored) in told {
        match stored {
            Ok(()) => answered += 1,
            Err(NotStored::Unknown(_)) => {}
            Err(refused) => panic!("run {run}: {title}: {refused}"),
        }
    }
    answered
}

#[test]
fn a_disk_that_fails_at_random_gets_every_write_once_and_in_order() {
    let runs: u64 = std::env::var(RUNS_ENV).map_or(12, |runs| runs.parse().unwrap());
    let draws = Draws::new(4242);
    let (mut accepted, mut answered, mut failed) = (0_usize, 0_usize, 0);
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
        // What a caller was told of each write it asked for, by its title.
        let told = Arc::new(Mutex::new(Vec::new()));
        let begin = || {
            faults.commits.store(draws.below(250), Ordering::SeqCst);
            faults.landed.store(draws.below(150), Ordering::SeqCst);
            faults.reads.store(draws.below(600), Ordering::SeqCst);
            faults.reopens.store(draws.below(300), Ordering::SeqCst);
        };
        begin();
        let mut asked = 0;
        for number in 0..300 + draws.below(300) {
            let id = format!("row{}", draws.below(ROWS));
            let title = format!("{run}-{number}");
            let removes = draws.below(5) == 0;
            let event = if removes {
                removed(&id)
            } else {
                titled(&id, &title)
            };
            // At the limit only what a caller waits for is all kept.
            let asks = max_pending.is_some() || draws.below(2) == 0;
            let taken = if asks {
                let (taken, stored) = Operation::run(|| persister.persist(event));
                let (told, title) = (Arc::clone(&told), title.clone());
                stored.when_stored(move |stored| {
                    told.lock().unwrap().push((title, stored));
                });
                asked += 1;
                taken
            } else {
                persister.persist(event)
            };
            match taken {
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
                Err(error) => panic!("run {run}: {error}"),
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
        let told = std::mem::take(&mut *told.lock().unwrap());
        assert_eq!(told.len(), asked, "run {run}: not all were answered");
        answered += told_stored(run, told);
        let stored = common::changes_on_disk(&folder);
        assert_same(run, &stored, &expected);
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
        "{runs} runs, {accepted} changes stored once and in order, {answered} callers told \
         so, {failed} failures of the disk"
    );
    assert!(answered > 0);
    assert!(failed > runs, "too few failures: {failed}");
}
