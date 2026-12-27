//! Closing a store: every write that returned Ok is on the disk when `close`
//! returns Ok, and nothing waits on a store that is closing.
//!
//! `MYKO_NODE_STORE_CLOSE_ROUNDS` sets how many times the race is run with a
//! pending limit, and again without one.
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
    num::NonZeroU64,
    sync::{Arc, Barrier, mpsc},
    time::{Duration, Instant},
};

use common::held::{LIMIT, Release, close, note, open, spawn, titled};
use myko_node_store::{CLOSED, NodeStore, StoreOptions};
use myko_server::DurableStore as _;

const ROUNDS_ENV: &str = "MYKO_NODE_STORE_CLOSE_ROUNDS";
const WRITERS: u64 = 8;
/// The close begins within this many microseconds of the first write. An
/// unoptimized build signs so slowly that a longer one only adds backlog.
const WINDOW: u64 = if cfg!(debug_assertions) { 60 } else { 3000 };
/// More than a writer gets through before the close, so every round closes
/// while all of them write.
const WRITES: u64 = 100_000;

fn race(name: &str, max_pending: Option<NonZeroU64>) {
    let rounds: u64 = std::env::var(ROUNDS_ENV).map_or(200, |rounds| rounds.parse().unwrap());
    let options = StoreOptions {
        max_pending,
        // This is about the writes. A close syncs the history index six times or
        // more, and a busy disk can take longer for those than the default.
        flush_limit: Some(LIMIT),
        ..StoreOptions::default()
    };
    let (mut accepted, mut cut_off) = (0, 0);
    for round in 0..rounds {
        let folder = common::folder(name);
        let store = NodeStore::open_with(&folder, options).unwrap();
        let begin = Arc::new(Barrier::new(usize::try_from(WRITERS).unwrap() + 1));
        let (done, writers) = mpsc::channel();
        for writer in 0..WRITERS {
            let persister = store.persister();
            let begin = Arc::clone(&begin);
            let done = done.clone();
            std::thread::spawn(move || {
                begin.wait();
                let mut ok = Vec::new();
                let mut refused = None;
                for write in 0..WRITES {
                    let id = format!("{writer}-{write}");
                    match persister.persist(note(&id)) {
                        Ok(()) => ok.push(id),
                        Err(error) => {
                            refused = Some(error.message);
                            break;
                        }
                    }
                }
                done.send((ok, refused)).unwrap();
            });
        }
        begin.wait();
        std::thread::sleep(Duration::from_micros(round * 37 % WINDOW));
        store.close().unwrap();

        let mut ok = BTreeSet::new();
        for _ in 0..WRITERS {
            let (ids, refused) = writers
                .recv_timeout(LIMIT)
                .unwrap_or_else(|_| panic!("round {round}: a writer hung"));
            if let Some(refused) = refused {
                assert_eq!(refused, CLOSED, "round {round}");
                cut_off += 1;
            }
            ok.extend(ids);
        }
        drop(store);
        let held: BTreeSet<_> = common::ids_on_disk(&folder).into_iter().collect();
        assert_eq!(
            ok.difference(&held).count(),
            0,
            "round {round}: writes that returned Ok are not on the disk, of {}",
            ok.len()
        );
        assert_eq!(
            held.len(),
            ok.len(),
            "round {round}: a refused write landed"
        );
        accepted += ok.len();
        std::fs::remove_dir_all(&folder).unwrap();
    }
    println!(
        "{name}: {rounds} closes, {accepted} writes returned Ok and all are on the disk, \
         {cut_off} writers were cut off by the close"
    );
    assert!(cut_off > 0, "no close met a writer");
}

#[test]
fn every_write_accepted_before_or_during_a_close_is_on_the_disk() {
    race("close-race", None);
}

#[test]
fn every_write_accepted_before_or_during_a_close_is_on_the_disk_with_a_limit() {
    race("close-race-limit", NonZeroU64::new(4));
}

#[test]
fn after_a_close_a_write_a_flush_and_a_status_return_at_once() {
    for max_pending in [None, NonZeroU64::new(1)] {
        let options = StoreOptions {
            max_pending,
            ..StoreOptions::default()
        };
        let (store, _control, path) = open("after-close", options);
        store.persister().persist(note("n1")).unwrap();
        store.close().unwrap();
        for _ in 0..3 {
            let persister = store.persister();
            let write = spawn(move || persister.persist(note("late")).unwrap_err().message);
            assert_eq!(write.recv_timeout(LIMIT).as_deref(), Ok(CLOSED));
            let persister = store.persister();
            let flush = spawn(move || persister.flush());
            assert_eq!(flush.recv_timeout(LIMIT), Ok(Err(CLOSED.to_owned())));
        }
        let asked = Arc::clone(&store);
        let status = spawn(move || asked.status());
        let status = status.recv_timeout(LIMIT).unwrap();
        assert_eq!((status.entries, status.pending), (1, 0));
        close(store, &path);
    }
}

#[test]
fn a_close_stores_the_last_write_of_each_row_that_was_kept_at_the_limit() {
    let options = StoreOptions {
        max_pending: NonZeroU64::new(1),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-kept", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    control.set(|disk| disk.hold = true);
    persister.persist(note("n1")).unwrap();
    control.until_holds(1);
    for id in ["n2", "n3", "n2"] {
        persister.persist(note(id)).unwrap();
    }
    let closing = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    assert!(closing.recv_timeout(Duration::from_millis(200)).is_err());
    assert_eq!(persister.persist(note("n4")).unwrap_err().message, CLOSED);
    control.set(|disk| disk.hold = false);
    assert_eq!(closing.recv_timeout(LIMIT), Ok(Ok(())));
    assert_eq!(control.ids(), ["n1", "n3", "n2"]);
    close(store, &path);
}

#[test]
fn a_close_on_a_disk_that_keeps_failing_gives_up_and_returns_the_error_each_time() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_millis(300)),
        retry_delay: Duration::from_millis(20),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-fails", options);
    control.set(|disk| disk.fail = true);
    let persister = store.persister();
    persister.persist(note("n1")).unwrap();
    let refused = store.close().unwrap_err();
    assert!(refused.contains("refused the commit"), "{refused}");
    assert!(
        refused.contains("1 accepted write(s) are not on the disk"),
        "{refused}"
    );
    // One try follows another until nothing was stored for the limit.
    control.until_failures(3);
    assert_eq!(store.close(), Err(refused));
    assert_eq!(persister.persist(note("n2")).unwrap_err().message, CLOSED);
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn a_close_waits_no_longer_than_its_limit_and_counts_what_is_not_stored() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_millis(300)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-late", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    control.set(|disk| disk.hold = true);
    for id in ["n1", "n2", "n3"] {
        persister.persist(note(id)).unwrap();
    }
    let closing = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    let late = closing.recv_timeout(LIMIT).unwrap().unwrap_err();
    assert!(
        late.contains("3 accepted write(s) are not on the disk"),
        "{late}"
    );
    assert!(
        late.contains("MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS"),
        "{late}"
    );
    assert_eq!(store.close(), Err(late));
    assert_eq!(persister.persist(note("n4")).unwrap_err().message, CLOSED);
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn a_store_dropped_without_a_close_makes_its_writes_durable() {
    let folder = common::folder("dropped");
    let store = NodeStore::open(&folder).unwrap();
    let persister = store.persister();
    let ids: Vec<String> = (0..300).map(|number| format!("n{number}")).collect();
    for id in &ids {
        persister.persist(note(id)).unwrap();
    }
    drop(store);
    assert_eq!(common::ids_on_disk(&folder), ids);
    // The server can hold the persister longer than the store lives.
    let late = spawn(move || persister.persist(note("late")).unwrap_err().message);
    assert_eq!(late.recv_timeout(LIMIT).as_deref(), Ok(CLOSED));
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row so large that a few of them fill a commit.
fn large(number: usize) -> myko::wire::MEvent {
    titled(&format!("n{number}"), &"x".repeat(1 << 20))
}

/// Each commit comes well within the limit, and all of them together do not.
#[test]
fn a_close_goes_on_past_its_limit_for_as_long_as_commits_succeed() {
    let limit = Duration::from_secs(4);
    let options = StoreOptions {
        flush_limit: Some(limit),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-progress", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    control.set(|disk| disk.hold = true);
    for number in 0..80 {
        persister.persist(large(number)).unwrap();
    }
    let began = Instant::now();
    let closing = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    let mut commits = 0;
    let closed = loop {
        match closing.recv_timeout(Duration::from_millis(1200)) {
            Ok(closed) => break closed,
            Err(_) => control.set(|disk| disk.passes += 1),
        }
        commits += 1;
        assert!(began.elapsed() < LIMIT, "the close did not end");
    };
    let took = began.elapsed();
    println!("80 rows of 1 MiB stored in at most {commits} commits, closed in {took:?}");
    assert_eq!(closed, Ok(()));
    assert!(took > limit * 2, "too fast to show anything: {took:?}");
    assert_eq!(control.ids().len(), 80);
    assert_eq!(store.status().pending, 0);
    close(store, &path);
}

/// The disk stores some, then hangs. The count is of what is left.
#[test]
fn a_close_gives_up_when_the_disk_hangs_partway_and_counts_what_is_left() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(1)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-partway", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    control.set(|disk| disk.hold = true);
    for number in 0..40 {
        persister.persist(large(number)).unwrap();
    }
    control.set(|disk| disk.passes = 2);
    let error = store.close().unwrap_err();
    let left = 40 - control.ids().len();
    assert!(left < 40 && left > 0, "{left} left");
    assert!(
        error.contains(&format!("{left} accepted write(s) are not on the disk")),
        "{left}: {error}"
    );
    assert_eq!(store.status().pending, u64::try_from(left).unwrap());
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn a_close_on_a_disk_that_hangs_and_comes_back_stores_everything() {
    // With no limit, a hang of any length is waited out.
    for flush_limit in [Some(Duration::from_secs(20)), None] {
        let options = StoreOptions {
            flush_limit,
            ..StoreOptions::default()
        };
        let (store, control, path) = open("close-back", options);
        let _release = Release(Arc::clone(&control));
        let persister = store.persister();
        control.set(|disk| disk.hold = true);
        for id in ["n1", "n2", "n3"] {
            persister.persist(note(id)).unwrap();
        }
        let closing = {
            let store = Arc::clone(&store);
            spawn(move || store.close())
        };
        assert!(closing.recv_timeout(Duration::from_secs(1)).is_err());
        control.set(|disk| disk.hold = false);
        assert_eq!(closing.recv_timeout(LIMIT), Ok(Ok(())));
        assert_eq!(control.ids(), ["n1", "n2", "n3"]);
        close(store, &path);
    }
}

/// The disk fails, with errors, and works again while the store closes.
#[test]
fn a_close_on_a_disk_that_fails_and_recovers_stores_everything() {
    let options = StoreOptions {
        retry_delay: Duration::from_millis(20),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-recovers", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    control.set(|disk| disk.fail = true);
    for id in ["n1", "n2", "n3"] {
        persister.persist(note(id)).unwrap();
    }
    let closing = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    control.until_failures(5);
    assert!(closing.is_empty(), "the close gave up at once");
    control.set(|disk| disk.fail = false);
    assert_eq!(closing.recv_timeout(LIMIT), Ok(Ok(())));
    assert_eq!(control.ids(), ["n1", "n2", "n3"]);
    close(store, &path);
}

/// The time starts at the close, not at the last commit before it.
#[test]
fn a_close_after_a_long_idle_time_waits_for_its_whole_limit() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(5)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-idle", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    persister.persist(note("n1")).unwrap();
    store.flush().unwrap();
    std::thread::sleep(Duration::from_millis(5500));
    control.set(|disk| disk.hold = true);
    persister.persist(note("n2")).unwrap();
    let closing = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    // Longer than a close waits for the last try of a disk it gave up.
    assert!(closing.recv_timeout(Duration::from_millis(1500)).is_err());
    control.set(|disk| disk.hold = false);
    assert_eq!(closing.recv_timeout(LIMIT), Ok(Ok(())));
    assert_eq!(control.ids(), ["n1", "n2"]);
    close(store, &path);
}

/// The journal opens again each time, and each time its first read fails.
/// That stores nothing, so it is no progress.
#[test]
fn a_disk_that_only_opens_again_is_given_up() {
    let options = StoreOptions {
        retry_delay: Duration::from_millis(20),
        // The first write needs the disk that this test runs on.
        flush_limit: Some(Duration::from_secs(2)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-reopens", options);
    let release = Release(Arc::clone(&control));
    let persister = store.persister();
    persister.persist(note("n1")).unwrap();
    // Not with a flush, because this real commit can take longer than the limit.
    let deadline = Instant::now() + LIMIT;
    while store.status().pending > 0 {
        assert!(Instant::now() < deadline, "the first write is not stored");
        std::thread::sleep(Duration::from_millis(1));
    }
    control.set(|disk| {
        disk.fail = true;
        // The one that looks for the newest entry.
        disk.reads_each_open = Some(0);
    });
    persister.persist(note("n2")).unwrap();
    let closing = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    let gave_up = closing
        .recv_timeout(Duration::from_secs(10))
        .expect("the close did not give up")
        .unwrap_err();
    assert!(
        gave_up.contains("1 accepted write(s) are not on the disk"),
        "{gave_up}"
    );
    drop(release);
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn a_close_that_gave_up_leaves_the_disk_alone() {
    let options = StoreOptions {
        retry_delay: Duration::from_millis(20),
        flush_limit: Some(Duration::from_millis(300)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-ends", options);
    let _release = Release(Arc::clone(&control));
    control.set(|disk| disk.fail = true);
    store.persister().persist(note("n1")).unwrap();
    store.close().unwrap_err();
    let tried = control.failures();
    assert!(tried > 1, "{tried} tries");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(control.failures(), tried, "it still tries");
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

/// What a slow commit and a disk that hangs have in common is said, because
/// the store cannot tell them apart.
#[test]
fn giving_up_on_a_disk_with_no_error_says_it_may_only_be_slow() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_millis(100)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("close-slow", options);
    let _release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    store.persister().persist(note("n1")).unwrap();
    let late = store.close().unwrap_err();
    assert!(
        late.contains("one commit may take longer than the limit"),
        "{late}"
    );
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

/// The last write is stored and answered, and then the disk hangs while the
/// thread lets go of its files. The close gives up there too.
#[test]
fn a_disk_that_hangs_after_the_last_commit_does_not_hold_the_close() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(2)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("hangs-at-the-end", options);
    let release = Release(Arc::clone(&control));
    store.persister().persist(note("n1")).unwrap();
    store.flush().unwrap();
    control.set(|disk| disk.hold_end = true);
    let closing = Arc::clone(&store);
    let closed = spawn(move || closing.close());
    let error = closed.recv_timeout(LIMIT).unwrap().unwrap_err();
    assert!(
        error.contains("every accepted write is on the disk"),
        "{error}"
    );
    assert_eq!(control.ids(), ["n1"]);
    assert_eq!(store.close(), Err(error), "a later close says the same");
    drop(release);
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}
