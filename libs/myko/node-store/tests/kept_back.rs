//! Writes the store keeps back: those of an operation that still runs, and
//! the last values of rows while too many wait. What makes them go on, and
//! which of them may be left out.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{num::NonZeroU64, sync::Arc, time::Duration};

use common::{
    edited::EditedRow,
    held::{LIMIT, Release, close, note, open, spawn, titled},
    note::{StoreNote, StoreNoteId},
};
use myko::{
    server::{EventRecord, GroupedWrite, Operation, OperationProvenance},
    wire::{MEvent, MEventType},
};
use myko_node_store::StoreOptions;
use myko_server::{DurableStore as _, MykoServer};

/// An operation that still runs is never parted by a limit here.
const TOGETHER: StoreOptions = StoreOptions {
    max_pending: None,
    retry_delay: Duration::from_millis(5),
    flush_limit: None,
    stall_limit: None,
    together_limit: None,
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

#[test]
fn a_close_stores_what_an_operation_that_still_runs_wrote() {
    let (store, control, path) = open("kept-close", TOGETHER);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.persist(note("n1")).unwrap();
        let closing = Arc::clone(&store);
        let closed = spawn(move || closing.close());
        assert_eq!(closed.recv_timeout(LIMIT), Ok(Ok(())));
        assert_eq!(control.ids(), ["n1"]);
    });
    // Its first write is there, and it ended after the close.
    let answer = spawn(move || unstored.wait());
    answer.recv_timeout(LIMIT).expect("it was answered").ok();
    drop(persister);
    close(store, &path);
}

#[test]
fn a_server_that_loads_sees_what_an_operation_that_still_runs_wrote() {
    let (store, _control, path) = open("kept-rows", TOGETHER);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.persist(note("n1")).unwrap();
        let loading = Arc::clone(&store);
        let loaded = spawn(move || {
            let server = MykoServer::builder().with_store(loading).build();
            server.load_store().unwrap();
            let id = StoreNoteId::from(Arc::<str>::from("n1"));
            server.ctx().entity_snapshot::<StoreNote>(&id).is_some()
        });
        assert_eq!(loaded.recv_timeout(LIMIT), Ok(true));
    });
    unstored.wait().unwrap();
    drop(persister);
    close(store, &path);
}

/// The caller of a group can be what keeps the operation from its end.
#[test]
fn a_group_that_somebody_waits_for_does_not_wait_for_an_operation_that_still_runs() {
    let (store, control, path) = open("kept-group", TOGETHER);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.persist(titled("shared", "first")).unwrap();
        let persister = store.persister();
        let grouped = spawn(move || {
            let write = GroupedWrite {
                record: made_by("ann", "group", titled("shared", "second")),
                preview: None,
            };
            persister.persist_whole(vec![write], Some(("group", &"ann".into())))
        });
        assert_eq!(grouped.recv_timeout(LIMIT), Ok(Ok(())));
        assert_eq!(control.ids(), ["shared", "shared"]);
    });
    unstored.wait().unwrap();
    drop(persister);
    close(store, &path);
}

/// Every step of what a user made can be undone, so each is stored.
#[test]
fn only_values_that_no_user_made_and_nobody_waits_for_are_left_out() {
    let options = StoreOptions {
        max_pending: NonZeroU64::new(1),
        ..TOGETHER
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
        ..TOGETHER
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

/// Others see the rows of a group before it is handed over. An answer that
/// rests on them waits for it.
#[test]
fn a_group_that_is_being_made_is_waited_for() {
    let (store, _control, path) = open("kept-announced", TOGETHER);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let context = Arc::new(server.ctx());
    let persister = store.persister();
    let (read, answer) = (Arc::clone(&context), flume::unbounded());
    let ((), unstored) = Operation::run(|| {
        persister.announce_whole();
        let reads = spawn(move || read.operate(|| ()).1);
        let reads = reads.recv_timeout(LIMIT).unwrap();
        reads.when_stored(move |stored| answer.0.send(stored).unwrap());
        assert!(answer.1.recv_timeout(Duration::from_millis(300)).is_err());
        let write = GroupedWrite {
            record: made_by("ann", "group", note("n1")),
            preview: None,
        };
        let finished = Some(("group", &"ann".into()));
        persister.persist_whole(vec![write], finished).unwrap();
        assert!(answer.1.recv_timeout(Duration::from_millis(300)).is_err());
    });
    unstored.wait().unwrap();
    assert_eq!(answer.1.recv_timeout(LIMIT), Ok(Ok(())));
    drop((server, context, persister));
    close(store, &path);
}

/// What says that a transaction is at its end comes after what it wrote, also
/// when an operation that still runs wrote that.
#[test]
fn the_end_of_a_transaction_waits_for_the_writes_of_it() {
    let (store, control, path) = open("kept-end", TOGETHER);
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
        assert_eq!(control.ids(), ["n1"]);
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
