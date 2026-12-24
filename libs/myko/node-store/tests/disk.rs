//! A disk that holds its commits, or refuses them: what a flush and a write
//! report while it does.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::arithmetic_side_effects,
    clippy::significant_drop_tightening,
    clippy::similar_names
)]

mod common;

use std::{
    num::NonZeroU64,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use common::held::{LIMIT, Release, close, note, open, spawn};
use myko::{
    entities::framework_reports::GetPersistHealth, hyphae::Gettable as _, request::RequestContext,
};
use myko_journal::Journal as _;
use myko_node_store::StoreOptions;
use myko_server::{DurableStore as _, MykoServer};

/// Options under which only a flush tries a failed disk again.
fn never_by_itself() -> StoreOptions {
    StoreOptions {
        retry_delay: Duration::from_secs(3600),
        ..StoreOptions::default()
    }
}

/// How long a test waits to be sure something did not happen.
const QUIET: Duration = Duration::from_millis(400);

#[test]
fn a_flush_does_not_return_and_nothing_is_durable_while_the_commit_is_held() {
    let (store, control, path) = open("held-commit", StoreOptions::default());
    let _release = Release(Arc::clone(&control));
    let founding = control.committed();
    let persister = store.persister();
    let health = persister.health();
    let persisted = health.total_persisted.load(Ordering::SeqCst);

    // The node's thread stalls on the commit of a first write, so the next
    // writes and the flush's barrier wait together and meet the store as
    // one group, whose commit is then held too.
    control.set(|disk| disk.hold = true);
    persister.persist(note("n0")).unwrap();
    control.until_holds(1);
    for id in ["n1", "n2", "n3"] {
        persister.persist(note(id)).unwrap();
    }
    let flushing = {
        let store = Arc::clone(&store);
        spawn(move || store.flush())
    };
    std::thread::sleep(QUIET);
    control.set(|disk| disk.passes = 1);
    control.until_holds(2);

    assert!(
        flushing.recv_timeout(QUIET).is_err(),
        "the flush returned while the commit was held"
    );
    assert_eq!(
        health.total_persisted.load(Ordering::SeqCst),
        persisted + 1,
        "a write was reported durable while its commit was held"
    );
    assert_eq!(control.committed(), founding + 1);

    control.set(|disk| disk.hold = false);
    flushing.recv().unwrap().unwrap();
    assert_eq!(health.total_persisted.load(Ordering::SeqCst), persisted + 4);
    assert_eq!(control.committed(), founding + 4);
    close(store, &path);
}

#[test]
fn while_the_disk_fails_a_flush_fails_and_every_write_waits_in_order() {
    let (store, control, path) = open("failed-commit", never_by_itself());
    let founding = control.committed();
    let persister = store.persister();

    // The store must not try again by itself while this test looks.
    control.set(|disk| disk.fail = true);
    persister.persist(note("n1")).unwrap();
    let refused = store.flush().unwrap_err();
    assert!(refused.contains("refused the commit"), "{refused}");

    persister.persist(note("n2")).unwrap();
    assert!(store.flush().is_err(), "a flush passed on a failing disk");
    persister.persist(note("n3")).unwrap();
    let status = store.status();
    assert!(status.failure.is_some());
    assert_eq!(status.pending, 3);
    assert_eq!(control.committed(), founding);

    control.set(|disk| disk.fail = false);
    // The disk works again, and nothing has reached it yet.
    assert!(store.status().failure.is_some());
    store.flush().unwrap();
    assert_eq!(control.ids(), ["n1", "n2", "n3"]);
    let status = store.status();
    assert_eq!((status.failure, status.pending), (None, 0));
    persister.persist(note("n4")).unwrap();
    store.flush().unwrap();
    assert_eq!(control.committed(), founding + 4);
    close(store, &path);
}

/// The store builds the entries of an outage in groups. More writes than
/// one group holds, and none is lost or moved.
#[test]
fn more_writes_than_one_group_wait_out_an_outage() {
    let (store, control, path) = open("long-outage", never_by_itself());
    let persister = store.persister();
    control.set(|disk| disk.fail = true);
    persister.persist(note("first")).unwrap();
    store.flush().unwrap_err();
    let mut ids = vec!["first".to_owned()];
    for number in 0..2600 {
        let id = format!("n{number}");
        persister.persist(note(&id)).unwrap();
        ids.push(id);
    }
    let health = persister.health();
    assert!(health.consecutive_errors.load(Ordering::SeqCst) > 0);
    assert_eq!(health.queued.load(Ordering::SeqCst), 2601);
    control.set(|disk| disk.fail = false);
    let commits = store.status().commits;
    // Long enough for an unoptimized build to sign them all.
    while store.flush().is_err() {}
    assert_eq!(control.ids(), ids);
    // One for what waited, and at least two for more than a group holds.
    assert!(store.status().commits >= commits + 3);
    assert_eq!(health.queued.load(Ordering::SeqCst), 0);
    assert_eq!(health.consecutive_errors.load(Ordering::SeqCst), 0);
    close(store, &path);
}

/// A backlog is stored step by step, so a commit does not wait for its end.
#[test]
fn a_backlog_reaches_the_disk_in_groups() {
    let (store, control, path) = open("backlog", StoreOptions::default());
    let _release = Release(Arc::clone(&control));
    let founding = control.committed();
    let persister = store.persister();
    control.set(|disk| disk.hold = true);
    persister.persist(note("first")).unwrap();
    control.until_holds(1);
    for number in 0..2600 {
        persister.persist(note(&format!("n{number}"))).unwrap();
    }
    control.set(|disk| disk.passes = 2);
    control.until_holds(2);
    // One commit after the first holds a part of them.
    let group = control.committed() - founding - 1;
    assert!((1..=2048).contains(&group), "{group}");
    let queued = persister.health().queued.load(Ordering::SeqCst);
    assert_eq!(usize::try_from(queued).unwrap(), 2600 - group);
    control.set(|disk| disk.hold = false);
    while store.flush().is_err() {}
    assert_eq!(control.committed(), founding + 2601);
    close(store, &path);
}

#[test]
fn past_the_pending_limit_a_write_blocks_until_the_disk_catches_up_and_none_is_lost() {
    let options = StoreOptions {
        max_pending: NonZeroU64::new(2),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("pending-limit", options);
    let _release = Release(Arc::clone(&control));
    let founding = control.committed();
    let persister = store.persister();

    control.set(|disk| disk.hold = true);
    persister.persist(note("n1")).unwrap();
    persister.persist(note("n2")).unwrap();
    let blocked = {
        let persister = store.persister();
        spawn(move || persister.persist(note("n3")).map_err(|error| error.message))
    };
    assert!(
        blocked.recv_timeout(QUIET).is_err(),
        "a write past the limit did not wait"
    );

    control.set(|disk| disk.hold = false);
    blocked.recv().unwrap().unwrap();
    store.flush().unwrap();
    assert_eq!(control.committed(), founding + 3, "a write was lost");
    assert_eq!(store.status().pending, 0);
    close(store, &path);
}

#[test]
fn at_the_pending_limit_a_write_is_refused_while_the_disk_fails_and_the_failure_stays() {
    let options = StoreOptions {
        max_pending: NonZeroU64::new(2),
        ..never_by_itself()
    };
    let (store, control, path) = open("limit-failure", options);
    let persister = store.persister();
    control.set(|disk| disk.fail = true);
    persister.persist(note("n1")).unwrap();
    store.flush().unwrap_err();
    persister.persist(note("n2")).unwrap();
    control.set(|disk| disk.fail = false);
    for id in ["n3", "n4"] {
        let refused = persister.persist(note(id)).unwrap_err().message;
        assert!(refused.contains("2 writes wait"), "{id}: {refused}");
        assert!(refused.contains("refused the commit"), "{id}: {refused}");
        assert!(store.status().failure.is_some(), "{id}");
    }
    store.flush().unwrap();
    assert_eq!(control.ids(), ["n1", "n2"]);
    assert_eq!(store.status().failure, None);
    close(store, &path);
}

#[test]
fn after_a_failure_the_store_reaches_the_disk_by_itself_and_keeps_the_order() {
    let options = StoreOptions {
        retry_delay: Duration::from_millis(20),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("recovers", options);
    let _release = Release(Arc::clone(&control));
    let founding = control.committed();
    let persister = store.persister();

    // The first commit is held while more writes are accepted, so they wait
    // behind it when it fails.
    control.set(|disk| disk.hold = true);
    let ids: Vec<String> = (0..20).map(|number| format!("n{number}")).collect();
    let (first, rest) = ids.split_first().unwrap();
    persister.persist(note(first)).unwrap();
    control.until_holds(1);
    for id in rest {
        persister.persist(note(id)).unwrap();
    }
    control.set(|disk| {
        disk.fail = true;
        disk.hold = false;
    });
    control.until_failures(3);
    let status = store.status();
    let failure = status.failure.unwrap();
    assert!(failure.contains("refused the commit"), "{failure}");
    assert_eq!(status.pending, 20);
    persister.persist(note("during")).unwrap();
    assert_eq!(control.committed(), founding);

    // Nothing is asked of the store from here on.
    control.set(|disk| disk.fail = false);
    control.until_committed(founding + 21);
    let ids: Vec<_> = ids.into_iter().chain(["during".to_owned()]).collect();
    assert_eq!(control.ids(), ids, "the order changed, or a write was lost");

    // The disk has them a moment before the store says so.
    until("the store did not recover", || store.status().pending == 0);
    assert_eq!(store.status().failure, None);
    assert_eq!(persister.health().queued.load(Ordering::SeqCst), 0);
    persister.persist(note("after")).unwrap();
    store.flush().unwrap();
    assert_eq!(control.committed(), founding + 22);
    close(store, &path);
}

#[test]
fn a_journal_that_opens_again_without_its_entries_is_not_written() {
    let (store, control, path) = open("other-journal", never_by_itself());
    let persister = store.persister();
    persister.persist(note("n1")).unwrap();
    store.flush().unwrap();
    let committed = control.committed();
    control.set(|disk| disk.fail = true);
    persister.persist(note("n2")).unwrap();
    store.flush().unwrap_err();
    let kept = control.swap_journal();
    control.set(|disk| disk.fail = false);
    let refused = store.flush().unwrap_err();
    assert!(
        refused.contains("opened again without the entry"),
        "{refused}"
    );
    assert_eq!(control.committed(), committed);

    control.put_journal(kept);
    store.flush().unwrap();
    assert_eq!(control.ids(), ["n1", "n2"]);
    close(store, &path);
}

/// A write reads the journal several times, before and after its entry is
/// handed over. Whichever read fails, the write lands once.
#[test]
fn a_write_whose_read_of_the_journal_fails_is_written_once() {
    let options = StoreOptions {
        retry_delay: Duration::from_millis(1),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("failed-read", options);
    let _release = Release(Arc::clone(&control));
    let founding = control.committed();
    let persister = store.persister();
    let mut expected = Vec::new();
    let mut failed = 0;
    for reads in 0..30 {
        let id = format!("n{reads}");
        control.set(|disk| disk.reads_left = Some(reads));
        persister.persist(note(&id)).unwrap();
        control.until_committed(founding + expected.len() + 1);
        control.set(|disk| {
            failed += u32::from(disk.reads_left.is_none());
            disk.reads_left = None;
        });
        store.flush().unwrap();
        expected.push(id);
        assert_eq!(control.ids(), expected, "after {reads} reads");
    }
    println!("a read failed in {failed} of 30 writes");
    assert!(failed > 3, "too few reads failed: {failed}");
    close(store, &path);
}

/// Waits until `done`, which nothing but time brings about.
fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn on_a_disk_that_hangs_the_status_answers_and_the_health_turns_bad_and_good_again() {
    let options = StoreOptions {
        stall_limit: Some(Duration::from_millis(500)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("hangs", options);
    let _release = Release(Arc::clone(&control));
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let request = Arc::new(RequestContext::internal(
        "hangs".into(),
        server.host_id,
        "test",
    ));
    let health = server.ctx().report(GetPersistHealth {}, request);
    let persister = store.persister();
    persister.persist(note("n0")).unwrap();
    store.flush().unwrap();
    let before = store.status();

    control.set(|disk| disk.hold = true);
    persister.persist(note("n1")).unwrap();
    control.until_holds(1);
    persister.persist(note("n2")).unwrap();
    // On a thread, so a status that waits for the disk fails the test.
    let asked = {
        let store = Arc::clone(&store);
        spawn(move || store.status())
    };
    let hung = asked
        .recv_timeout(Duration::from_secs(5))
        .expect("the status waited for the disk");
    assert_eq!(hung.pending, 2);
    assert_eq!(
        (hung.head, hung.entries),
        (before.head, before.entries),
        "an entry was shown that is not on the disk"
    );
    until("the store did not stall", || {
        store.status().failure.is_some()
    });
    until("the report stayed healthy", || !health.get().healthy);
    let error = health.get().last_error.clone().unwrap();
    assert!(
        error.contains("took none in for more than 500ms"),
        "{error}"
    );
    assert_eq!(health.get().queued, 2);

    control.set(|disk| disk.hold = false);
    store.flush().unwrap();
    let after = store.status();
    assert_eq!((after.failure, after.pending), (None, 0));
    assert_eq!(after.entries, before.entries + 2);
    until("the report stayed unhealthy", || health.get().healthy);
    assert_eq!(health.get().last_error, None);
    drop(server);
    close(store, &path);
}

/// A store that nothing is written to is not stalled, and neither is one that
/// stores all the time.
#[test]
fn a_store_that_is_idle_or_busy_is_not_stalled() {
    let options = StoreOptions {
        stall_limit: Some(Duration::from_millis(1500)),
        ..StoreOptions::default()
    };
    let (store, _control, path) = open("not-stalled", options);
    let persister = store.persister();
    let began = Instant::now();
    let mut number = 0;
    while began.elapsed() < Duration::from_secs(3) {
        persister.persist(note(&format!("n{number}"))).unwrap();
        number += 1;
        assert_eq!(store.status().failure, None);
        std::thread::sleep(Duration::from_millis(20));
    }
    store.flush().unwrap();
    std::thread::sleep(Duration::from_millis(1700));
    assert_eq!(store.status().failure, None);
    persister.persist(note("last")).unwrap();
    assert_eq!(store.status().failure, None);
    close(store, &path);
}

#[test]
fn at_the_pending_limit_a_write_is_refused_once_the_disk_has_hung_for_the_limit() {
    let options = StoreOptions {
        max_pending: NonZeroU64::new(1),
        stall_limit: Some(Duration::from_millis(300)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("limit-hangs", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    control.set(|disk| disk.hold = true);
    persister.persist(note("n1")).unwrap();
    let refused = {
        let persister = store.persister();
        spawn(move || persister.persist(note("n2")).unwrap_err().message)
    };
    let refused = refused.recv_timeout(LIMIT).unwrap();
    assert!(refused.contains("1 writes wait"), "{refused}");
    control.set(|disk| disk.hold = false);
    store.flush().unwrap();
    assert_eq!(control.ids(), ["n1"]);
    close(store, &path);
}

/// The head is read while commits land one after another. It never names an
/// entry that the disk does not hold.
#[test]
fn the_status_never_names_an_entry_that_is_not_on_the_disk() {
    let (store, control, path) = open("durable-head", StoreOptions::default());
    let persister = store.persister();
    let mut seen = std::collections::BTreeSet::new();
    for number in 0..300 {
        persister.persist(note(&format!("n{number}"))).unwrap();
        if number % 20 == 0 {
            until("nothing was stored", || store.status().pending < 5);
        }
        let status = store.status();
        let head = status.head.unwrap();
        // The disk is read after the status, so it can only hold more.
        assert!(
            control.records().entry(&head.entry).unwrap().is_some(),
            "entry {} is shown and not stored",
            head.number.get()
        );
        // The founding and the first levels come before the first write.
        assert_eq!(head.number.get(), status.entries + 2);
        seen.insert(head.number.get());
    }
    assert!(seen.len() > 5, "the head hardly moved: {seen:?}");
    close(store, &path);
}
