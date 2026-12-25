//! A disk that hangs is logged while it does. Alone in its process, because
//! it reads what every thread logs.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::{
    Log,
    held::{LIMIT, Release, close, note, open, spawn},
};
use myko::server::Operation;
use myko_node_store::StoreOptions;
use myko_server::DurableStore as _;

#[test]
fn a_disk_that_hangs_is_logged_for_as_long_as_it_does() {
    let options = StoreOptions {
        flush_limit: None,
        ..StoreOptions::default()
    };
    let (store, control, path) = open("hang-logged", options);
    let release = Release(Arc::clone(&control));
    let lines = Log::default().every_thread();
    let hangs = || {
        let lines = lines().into_iter();
        lines
            .filter(|line| line.contains("no write is reaching the disk"))
            .count()
    };
    // Nothing waits, however long that is.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(hangs(), 0);
    control.set(|disk| disk.hold = true);
    // One command, and nobody behind it.
    let persister = store.persister();
    let ((), stored) = Operation::run(|| persister.persist(note("n1")).unwrap());
    let stored = spawn(move || stored.wait());
    let deadline = Instant::now() + LIMIT;
    while hangs() < 2 {
        assert!(Instant::now() < deadline, "{:#?}", lines());
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(release);
    stored.recv_timeout(LIMIT).unwrap().unwrap();
    let logged = hangs();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(hangs(), logged);
    drop(persister);
    close(store, &path);
}
