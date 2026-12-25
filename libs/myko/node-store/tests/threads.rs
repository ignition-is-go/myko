//! A store that is gone leaves no thread behind.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking"
)]

mod common;

use std::time::{Duration, Instant};

use myko_node_store::NodeStore;

/// How many threads of this process have a name that starts as `name` does.
fn threads(name: &str) -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .filter(|found| found.starts_with(name))
        .count()
}

#[test]
fn a_store_that_is_gone_leaves_no_thread() {
    let folder = common::folder("threads");
    for _ in 0..3 {
        let store = NodeStore::open(&folder).unwrap();
        // A thread takes its name once it runs.
        let deadline = Instant::now() + Duration::from_secs(20);
        while threads("myko-node-histo") == 0 {
            assert!(Instant::now() < deadline, "the name is another one");
            std::thread::sleep(Duration::from_millis(1));
        }
        store.close().unwrap();
        drop(store);
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while threads("myko-node") > 0 {
        assert!(
            Instant::now() < deadline,
            "{} threads are left",
            threads("myko-node")
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
