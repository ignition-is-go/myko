//! A process that starts programs, and closes its store and opens it again
//! meanwhile. A program that starts has a copy of every open file of its parent
//! until it runs, and a lock on a file stays for as long as one copy does.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

use myko_node_store::NodeStore;

/// Each open takes the lock of the folder and the lock of the journal.
const OPENS: usize = 200;

#[test]
fn a_store_that_was_dropped_opens_again_while_programs_start() {
    let folder = common::folder("lock");
    let done = AtomicBool::new(false);
    let refused: Vec<String> = std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    assert!(Command::new("true").status().unwrap().success());
                }
            });
        }
        let refused = (0..OPENS)
            .filter_map(|_| NodeStore::open(&folder).err())
            .map(|error| error.to_string())
            .collect();
        done.store(true, Ordering::Relaxed);
        refused
    });
    assert!(
        refused.is_empty(),
        "{} refused: {refused:#?}",
        refused.len()
    );
    std::fs::remove_dir_all(&folder).unwrap();
}
