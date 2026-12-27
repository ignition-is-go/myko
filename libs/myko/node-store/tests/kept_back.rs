//! What a flush does with a command that still runs, and which values are left
//! out while too many wait.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{num::NonZeroU64, sync::Arc, time::Duration};

use common::{
    edited::EditedRow,
    held::{LIMIT, Release, close, cut as cut_at, note, open, open_again, spawn, titled},
    note::{StoreNote, StoreNoteId},
};
use myko::{
    identity::UserId,
    server::{EventRecord, Operation, OperationProvenance},
    wire::{MEvent, MEventType},
};
use myko_node_store::StoreOptions;
use myko_server::{DurableStore as _, MykoServer};

const PATIENT: StoreOptions = StoreOptions {
    max_pending: None,
    retry_delay: Duration::from_millis(5),
    // Nobody waits for ever when a flush never comes.
    flush_limit: Some(LIMIT),
    stall_limit: None,
    raise_logged_every: None,
    gap: Duration::from_millis(20),
};

/// `event` as a command of `user` in the transaction `tx` writes it.
fn made_by(user: &str, tx: &str, mut event: MEvent) -> EventRecord {
    event.tx = tx.into();
    let provenance = Some(OperationProvenance {
        request_tx: tx.into(),
        command_id: "Edit".into(),
        actor_user_id: Some(user.into()),
        undo_of_tx: None,
        unverified_client_id: None,
        lineage: Vec::new(),
    });
    EventRecord { event, provenance }
}

/// A flush, a load and the answer of somebody else go through a command that
/// runs. A close lets it write until its end.
#[test]
fn a_command_that_runs_holds_up_nobody_and_a_close_waits_for_it() {
    let (store, control, path) = open("kept-through", PATIENT);
    let persister = store.persister();
    let (closed, unstored) = Operation::run(|| {
        persister.persist(note("a1")).unwrap();
        // It can flush what it wrote itself.
        store.flush().unwrap();
        assert_eq!(control.ids(), ["a1"]);
        persister.persist(note("a2")).unwrap();
        let loads = Arc::clone(&store);
        let loaded = spawn(move || {
            let server = MykoServer::builder().with_store(loads).build();
            server.load_store().unwrap();
            let id = StoreNoteId::from(Arc::<str>::from("a2"));
            server.ctx().entity_snapshot::<StoreNote>(&id).is_some()
        });
        assert_eq!(loaded.recv_timeout(LIMIT), Ok(true));
        let beside = store.persister();
        let ended = spawn(move || Operation::run(|| beside.persist(note("b"))).1.wait());
        assert_eq!(ended.recv_timeout(LIMIT), Ok(Ok(())));
        assert_eq!(control.ids(), ["a1", "a2", "b"]);
        let closing = Arc::clone(&store);
        let closed = spawn(move || closing.close());
        assert!(closed.recv_timeout(Duration::from_millis(300)).is_err());
        persister.persist(note("a3")).unwrap();
        closed
    });
    unstored.wait().unwrap();
    closed.recv_timeout(LIMIT).unwrap().unwrap();
    store.close().unwrap();
    assert_eq!(control.ids(), ["a1", "a2", "b", "a3"]);
    drop((persister, store));
    // It has its end, so nothing was interrupted.
    let store = open_again(&control, &path, PATIENT);
    assert!(store.persister().interrupted().is_empty());
    close(store, &path);
}

/// An undo is one whole. No flush goes through it, whatever the gap is.
#[test]
fn a_flush_does_not_go_through_a_whole() {
    let options = StoreOptions {
        gap: Duration::ZERO,
        ..PATIENT
    };
    let (store, control, path) = open("kept-whole", options);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.persist(note("before")).unwrap();
        persister.begin_whole();
        persister.persist(note("w1")).unwrap();
        let beside = Arc::clone(&store);
        let flushed = spawn(move || beside.flush());
        assert!(flushed.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(!control.ids().contains(&"w1".to_owned()));
        persister.persist(note("w2")).unwrap();
        persister.end_whole(None).unwrap();
        assert_eq!(flushed.recv_timeout(LIMIT), Ok(Ok(())));
        assert_eq!(control.ids(), ["before", "w1", "w2"]);
    });
    unstored.wait().unwrap();
    drop(persister);
    close(store, &path);
}

/// A flush could not end before the end of the whole, so it looks for a gap from
/// there on. The command ends soon after, and all of it is one commit.
#[test]
fn a_command_whose_whole_takes_long_is_one_commit() {
    let options = StoreOptions {
        gap: Duration::from_millis(500),
        ..PATIENT
    };
    let (store, control, path) = open("kept-long-whole", options);
    let before = store.status().commits;
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.begin_whole();
        persister.persist(note("w1")).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        persister.persist(note("w2")).unwrap();
        persister.end_whole(None).unwrap();
        std::thread::sleep(Duration::from_millis(50));
    });
    unstored.wait().unwrap();
    assert_eq!(control.ids(), ["w1", "w2"]);
    assert_eq!(store.status().commits, before + 1);
    drop(persister);
    close(store, &path);
}

/// The whole says that the transaction is at its end, as that of an undo does.
/// The command has all it wrote on the disk then, also when it goes on for long
/// before it answers.
#[test]
fn a_command_whose_whole_ends_its_transaction_is_not_cut_after_it() {
    let options = StoreOptions {
        gap: LIMIT * 10,
        ..PATIENT
    };
    let (store, control, path) = open("kept-ended-whole", options);
    let before = store.status().commits;
    let from = control.committed();
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.begin_whole();
        let record = made_by("ann", "undo", note("w1"));
        persister.persist_record(record).unwrap();
        persister
            .end_whole(Some(("undo", &UserId::from("ann"))))
            .unwrap();
        // It does not look for a gap either.
        control.until_committed(from + 1);
    });
    unstored.wait().unwrap();
    assert_eq!(control.ids(), ["w1"]);
    assert_eq!(store.status().commits, before + 1);
    drop(persister);
    close(store, &path);
}

/// What it writes after that is a part of its own.
#[test]
fn what_a_command_writes_after_its_transaction_ended_is_listed_alone() {
    let (store, control, path) = open("kept-after-whole", PATIENT);
    let persister = store.persister();
    let (cut, unstored) = Operation::run(|| {
        persister.begin_whole();
        persister.persist(note("w2")).unwrap();
        persister
            .end_whole(Some(("undo", &UserId::from("ben"))))
            .unwrap();
        persister.persist(note("late")).unwrap();
        store.flush().unwrap();
        *control.ends().last().unwrap()
    });
    unstored.wait().unwrap();
    let (half, half_path) = cut_at(&control, &path, cut, "kept-after-whole-cut");
    let after = open_again(&half, &half_path, PATIENT);
    let listed = after.persister().interrupted();
    assert_eq!(listed.len(), 1);
    let rows: Vec<_> = listed[0].rows.iter().map(|row| &*row.id).collect();
    assert_eq!(rows, ["late"]);
    close(after, &half_path);
    drop(persister);
    close(store, &path);
}

/// A close waits for a command no longer than the limit. What it wrote is
/// stored, and the next start says that it has no end.
#[test]
fn a_close_goes_through_a_command_that_does_not_end() {
    let options = StoreOptions {
        // The real commits of this close have to be shorter.
        flush_limit: Some(Duration::from_secs(5)),
        ..PATIENT
    };
    let (store, control, path) = open("kept-given-up", options);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.persist(note("half")).unwrap();
        let closing = Arc::clone(&store);
        let closed = spawn(move || closing.close());
        assert_eq!(closed.recv_timeout(LIMIT), Ok(Ok(())));
        assert!(persister.persist(note("more")).is_err());
    });
    let answer = spawn(move || unstored.wait());
    assert!(answer.recv_timeout(LIMIT).unwrap().is_err());
    assert_eq!(control.ids(), ["half"]);
    drop((persister, store));
    let store = open_again(&control, &path, options);
    let interrupted = store.persister().interrupted();
    assert_eq!(interrupted.len(), 1);
    assert_eq!(&*interrupted[0].rows[0].id, "half");
    close(store, &path);
}

/// Every step of what a user made can be undone, so each is stored.
#[test]
fn only_values_that_no_user_made_and_nobody_waits_for_are_left_out() {
    let options = StoreOptions {
        max_pending: NonZeroU64::new(1),
        ..PATIENT
    };
    let (store, control, path) = open("kept-users", options);
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    store.persister().persist(note("first")).unwrap();
    control.until_holds(1);
    let persister = store.persister();
    let mut answers = Vec::new();
    for number in 0..5 {
        let title = number.to_string();
        let made = made_by("ann", &title, titled("user", &title));
        persister.persist_record(made).unwrap();
        persister.persist(titled("live", &title)).unwrap();
        let ((), unstored) = Operation::run(|| {
            persister.persist(titled("asked", &title)).unwrap();
        });
        answers.push(unstored);
    }
    drop(release);
    for unstored in answers {
        spawn(move || unstored.wait())
            .recv_timeout(LIMIT)
            .unwrap()
            .unwrap();
    }
    store.flush().unwrap();
    let ids = control.ids();
    let count = |id: &str| ids.iter().filter(|held| *held == id).count();
    assert_eq!((count("user"), count("asked"), count("live")), (5, 5, 1));
    drop(persister);
    close(store, &path);
}

/// Nobody writes again or flushes, and the last value reaches the disk.
#[test]
fn the_last_value_of_a_row_is_stored_once_the_disk_is_back() {
    let options = StoreOptions {
        max_pending: NonZeroU64::new(1),
        ..PATIENT
    };
    let (store, control, path) = open("kept-last", options);
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    let founding = control.committed();
    store.persister().persist(note("first")).unwrap();
    control.until_holds(1);
    for title in ["a", "b", "c"] {
        store.persister().persist(titled("live", title)).unwrap();
    }
    drop(release);
    control.until_committed(founding + 2);
    assert_eq!(control.ids(), ["first", "live"]);
    close(store, &path);
}

/// What says that a transaction is at its end comes after what it wrote, also
/// when the operation that wrote it still runs.
#[test]
fn the_end_of_a_transaction_waits_for_the_writes_of_it() {
    let (store, control, path) = open("kept-end", PATIENT);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        let row = EditedRow {
            id: "r1".into(),
            value: 1,
        };
        let event = MEvent::from_item(&row, MEventType::SET, "host");
        persister
            .persist_record(made_by("ann", "t1", event))
            .unwrap();
        let ending = store.persister();
        let ended = spawn(move || ending.complete_transaction("t1", &"ann".into()));
        ended.recv_timeout(LIMIT).unwrap().unwrap();
        // Something else is stored meanwhile.
        let persister = store.persister();
        let beside = spawn(move || Operation::run(|| persister.persist(note("n1"))).1.wait());
        beside.recv_timeout(LIMIT).unwrap().unwrap();
        assert_eq!(control.ids(), ["r1", "n1"]);
    });
    unstored.wait().unwrap();
    store.flush().unwrap();
    let history = store.history().unwrap();
    let ended = history
        .user_transaction_history(&"ann".into(), "t1", &[])
        .unwrap();
    assert_eq!(ended.changes.len(), 1);
    let page = history
        .user_transaction_page(&"ann".into(), None, 9)
        .unwrap();
    assert_eq!(page.len(), 1, "it is not at its end");
    drop((server, persister, history));
    close(store, &path);
}
