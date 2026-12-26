//! How the writes that wait are cut into commits, and what the health says of
//! a backlog.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use common::held::{LIMIT, Release, close, note, open, spawn, titled};
use myko_node_store::StoreOptions;
use myko_server::DurableStore as _;

/// The most writes one commit covers.
const GROUP: u64 = 2048;

/// Writes that change nothing are done once they were compared. They do not
/// wait for a later write's commit.
#[test]
fn a_run_of_writes_that_change_nothing_counts_as_stored_in_steps() {
    let (store, control, path) = open("no-change", StoreOptions::default());
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    persister.persist(note("same")).unwrap();
    store.flush().unwrap();
    control.set(|disk| disk.hold = true);
    persister.persist(note("first")).unwrap();
    control.until_holds(1);
    let unchanged = 3000;
    for _ in 0..unchanged {
        persister.persist(note("same")).unwrap();
    }
    persister.persist(note("last")).unwrap();
    control.set(|disk| disk.passes = 1);
    control.until_holds(2);
    // The last step holds "last". A step is full with a number of writes or
    // after a time, so on a slow machine the ones before it can be of any size.
    let pending = store.status().pending;
    assert!(pending <= GROUP, "{pending} wait");
    control.set(|disk| disk.hold = false);
    close(store, &path);
}

/// A flush covers what was written before it, and not what keeps coming.
#[test]
fn a_flush_returns_while_a_writer_keeps_writing() {
    // More than one commit takes, so some always wait. A debug build takes many
    // milliseconds for an entry, and commits by time.
    let waiting = if cfg!(debug_assertions) {
        64
    } else {
        2 * GROUP
    };
    let options = StoreOptions {
        max_pending: NonZeroU64::new(waiting),
        ..StoreOptions::default()
    };
    let (store, _control, path) = open("flush-beside", options);
    let ends = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let (persister, ends) = (store.persister(), Arc::clone(&ends));
            spawn(move || {
                let mut number: u64 = 0;
                while !ends.load(Ordering::Relaxed) {
                    let id = format!("{writer}-{}", number % 10);
                    persister.persist(titled(&id, &number.to_string())).unwrap();
                    number += 1;
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    let flushed = {
        let store = Arc::clone(&store);
        spawn(move || store.flush())
    };
    let answer = flushed.recv_timeout(Duration::from_secs(30));
    ends.store(true, Ordering::Relaxed);
    for writer in writers {
        writer.recv_timeout(LIMIT).unwrap();
    }
    assert_eq!(answer, Ok(Ok(())));
    close(store, &path);
}

/// Commits succeed one after the other, and a write waits for longer than the
/// limit behind the others.
#[test]
fn a_backlog_that_outgrows_the_disk_shows_in_the_health_until_it_is_stored() {
    let limit = Duration::from_millis(500);
    let options = StoreOptions {
        stall_limit: Some(limit),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("behind", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    let health = persister.health();

    // A store that keeps up is healthy however long it is written to.
    let began = Instant::now();
    while began.elapsed() < limit * 2 {
        persister.persist(note("n")).unwrap();
        store.flush().unwrap();
        assert_eq!(health.trouble(), None);
    }

    control.set(|disk| disk.hold = true);
    // Eight of these fill a commit.
    let large = "x".repeat(1 << 20);
    for number in 0..200 {
        persister
            .persist(titled(&format!("n{number}"), &large))
            .unwrap();
    }
    let began = Instant::now();
    let why = loop {
        control.set(|disk| disk.passes += 1);
        std::thread::sleep(Duration::from_millis(50));
        if let Some(why) = health.behind()
            && health.stalled().is_none()
        {
            break why;
        }
        assert!(began.elapsed() < LIMIT, "the health never said so");
    };
    assert!(
        why.contains("they arrive faster than they are stored"),
        "{why}"
    );
    assert!(store.status().pending > 0);
    assert!(health.trouble().is_some());
    control.set(|disk| disk.hold = false);
    store.flush().unwrap();
    assert_eq!(health.trouble(), None);
    close(store, &path);
}
