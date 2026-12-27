//! A checked batch, as a policy is stored with, is one commit. A crash leaves
//! all of it or none, so no half of a policy is ever in force.
//!
//! `MYKO_NODE_STORE_CHECKED_KILLS` sets how many times a server is killed
//! while it writes batches.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

mod common;

use std::{
    collections::BTreeSet,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use common::held;
use item::{PolicyRow, PolicyRowId};
use myko::{
    prelude::*,
    server::{EventRecord, Persister, RevisionGuard},
    wire::MEvent,
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};

mod item {
    use myko::prelude::*;

    #[myko_item]
    pub struct PolicyRow {
        pub version: u64,
    }
}

const CHILD_ENV: &str = "MYKO_NODE_STORE_CHECKED_CHILD";
const SIZE_ENV: &str = "MYKO_NODE_STORE_CHECKED_SIZE";
const KILLS_ENV: &str = "MYKO_NODE_STORE_CHECKED_KILLS";
const SIZES: [usize; 2] = [20, 1000];

fn batch(size: usize, version: u64) -> Vec<EventRecord> {
    (0..size)
        .map(|at| {
            let row = PolicyRow {
                id: format!("r{at}").as_str().into(),
                version,
            };
            EventRecord {
                event: MEvent::set_from_value("PolicyRow", row.to_value(), "server"),
                provenance: None,
            }
        })
        .collect()
}

fn write(persister: &Arc<dyn Persister>, size: usize, version: u64) {
    let guard = RevisionGuard {
        entity_type: PolicyRow::ENTITY_NAME_STATIC.into(),
        item_id: "r0".into(),
        expected: None,
    };
    persister
        .persist_checked(batch(size, version), &guard)
        .unwrap();
}

/// The versions that the rows on the disk have. `None` is no row.
fn versions(store: &Arc<NodeStore>, size: usize) -> BTreeSet<Option<u64>> {
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let found = (0..size)
        .map(|at| {
            let id = PolicyRowId::from(Arc::<str>::from(format!("r{at}")));
            let row = server.ctx().entity_snapshot::<PolicyRow>(&id)?;
            Some(row.version)
        })
        .collect();
    drop(server);
    store.close().unwrap();
    found
}

/// The server process. It returns at once in the test run itself.
#[test]
#[ignore = "runs as the server process of the kill test"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let size = std::env::var(SIZE_ENV).unwrap().parse().unwrap();
    let store = NodeStore::open(Path::new(&folder)).unwrap();
    let first = store.status().head.unwrap().number.get() * 10;
    let persister = store.persister();
    write(&persister, size, first);
    store.flush().unwrap();
    std::fs::write(Path::new(&folder).join("ready"), "").unwrap();
    // An end for a child whose parent is gone.
    let until = Instant::now() + Duration::from_secs(20);
    for version in first + 1.. {
        write(&persister, size, version);
        if version % 4 == 0 {
            store.flush().unwrap();
        }
        if Instant::now() > until {
            return;
        }
    }
}

#[test]
fn a_kill_never_splits_a_checked_batch() {
    let kills: u32 = std::env::var(KILLS_ENV).map_or(10, |kills| kills.parse().expect("a count"));
    let mut draw = 11_u64;
    let (mut split, mut seen) = (Vec::new(), BTreeSet::new());
    for size in SIZES {
        let folder = common::folder(&format!("checked-kill-{size}"));
        for kill in 0..kills.div_ceil(2) {
            if kill % 10 == 9 {
                // A short journal opens fast.
                std::fs::remove_dir_all(&folder).unwrap();
            }
            drop(std::fs::remove_file(folder.join("ready")));
            let mut child = Command::new("sh")
                .args(["-c", r#"ulimit -c 0; exec "$0" "$@""#])
                .arg(std::env::current_exe().unwrap())
                .args(["child", "--exact", "--ignored"])
                .env(CHILD_ENV, &folder)
                .env(SIZE_ENV, size.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let until = Instant::now() + Duration::from_secs(60);
            while !folder.join("ready").exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            draw = draw.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            std::thread::sleep(Duration::from_micros((draw >> 33) % 30_000));
            child.kill().unwrap();
            child.wait().unwrap();
            let found = versions(&Arc::new(NodeStore::open(&folder).unwrap()), size);
            if found.len() > 1 {
                split.push(format!("{size} rows, kill {kill}: {found:?}"));
            }
            seen.extend(found);
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }
    println!("{kills} kills left {} versions", seen.len());
    assert!(seen.len() > 2, "no kill came after a write");
    assert!(split.is_empty(), "{} split: {split:#?}", split.len());
}

/// A batch that is accepted while the disk fails is kept whole, and is stored
/// in one commit when the disk is back.
#[test]
fn a_checked_batch_that_waits_for_the_disk_is_stored_in_one_commit() {
    const SIZE: usize = 500;
    let options = StoreOptions {
        max_pending: None,
        retry_delay: Duration::from_millis(1),
        flush_limit: Some(Duration::from_secs(5)),
        stall_limit: None,
        raise_logged_every: None,
        gap: Duration::from_millis(20),
    };
    for lands in [false, true] {
        let (store, control, folder) = held::open("checked-outage", options);
        write(&store.persister(), SIZE, 1);
        store.flush().unwrap();
        assert!(control.largest() >= SIZE);
        let failures = control.failures();
        control.set(|disk| {
            disk.fail = !lands;
            disk.lands_and_fails = lands;
        });
        write(&store.persister(), SIZE, 2);
        control.until_failures(failures + 1);
        control.set(|disk| disk.fail = false);
        store.flush().unwrap();
        store.close().unwrap();
        drop(store);
        let store = held::open_again(&control, &folder, options);
        assert_eq!(versions(&store, SIZE), BTreeSet::from([Some(2)]));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
