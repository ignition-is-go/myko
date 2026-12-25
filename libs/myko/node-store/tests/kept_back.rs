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

/// An operation that still runs is waited for as long as a test needs.
const PATIENT: StoreOptions = StoreOptions {
    max_pending: None,
    retry_delay: Duration::from_millis(5),
    flush_limit: None,
    stall_limit: None,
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

/// What a command wrote that still runs is stored as a whole or not at all,
/// also by a flush, a load and a close.
#[test]
fn a_flush_a_load_and_a_close_wait_for_the_end_of_an_operation() {
    let (store, control, path) = open("kept-whole", PATIENT);
    let runs = |ids: [&'static str; 2], meanwhile: Box<dyn FnOnce() -> bool + Send>| {
        let persister = store.persister();
        let ((), unstored) = Operation::run(|| {
            persister.persist(note(ids[0])).unwrap();
            let before = control.ids();
            let done = spawn(meanwhile);
            assert!(done.recv_timeout(Duration::from_millis(300)).is_err());
            assert_eq!(control.ids(), before);
            persister.persist(note(ids[1])).unwrap();
            drop(done);
        });
        unstored.wait().unwrap();
    };
    let flushes = Arc::clone(&store);
    runs(["a1", "a2"], Box::new(move || flushes.flush().is_ok()));
    let loads = Arc::clone(&store);
    let (loaded, load) = flume::bounded(1);
    let loading = move || {
        let server = MykoServer::builder().with_store(loads).build();
        server.load_store().unwrap();
        let id = |id: &str| StoreNoteId::from(Arc::<str>::from(id));
        let has = |note| {
            let row = server.ctx().entity_snapshot::<StoreNote>(&id(note));
            row.is_some()
        };
        loaded.send(has("b1") && has("b2")).unwrap();
        true
    };
    runs(["b1", "b2"], Box::new(loading));
    assert_eq!(load.recv_timeout(LIMIT), Ok(true));
    let closes = Arc::clone(&store);
    let (closed, close_is) = flume::bounded(1);
    let closing = move || closed.send(closes.close()).is_ok();
    runs(["c1", "c2"], Box::new(closing));
    assert_eq!(close_is.recv_timeout(LIMIT), Ok(Ok(())));
    assert_eq!(control.ids(), ["a1", "a2", "b1", "b2", "c1", "c2"]);
    close(store, &path);
}

/// The command never ends. A flush says which one it is, and a close stores
/// nothing of it and says so too.
#[test]
fn a_flush_and_a_close_give_up_on_an_operation_that_does_not_end() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_millis(400)),
        ..PATIENT
    };
    let (store, control, path) = open("kept-given-up", options);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.persist(note("half")).unwrap();
        let own = store.flush().unwrap_err();
        assert!(own.contains("wrote some of it itself"), "{own}");
        let flushing = Arc::clone(&store);
        let flushed = spawn(move || flushing.flush());
        let why = flushed.recv_timeout(LIMIT).unwrap().unwrap_err();
        assert!(why.contains(myko_node_store::FLUSH_TIMEOUT_ENV), "{why}");
        // Nobody else is held up.
        let beside = store.persister();
        let ended = spawn(move || Operation::run(|| beside.persist(note("beside"))).1.wait());
        assert_eq!(ended.recv_timeout(LIMIT), Ok(Ok(())));
        let closing = Arc::clone(&store);
        let closed = spawn(move || closing.close());
        let why = closed.recv_timeout(LIMIT).unwrap().unwrap_err();
        assert!(why.contains("1 accepted write"), "{why}");
        assert!(persister.persist(note("more")).is_err());
    });
    let answer = spawn(move || unstored.wait());
    assert!(answer.recv_timeout(LIMIT).unwrap().is_err());
    assert_eq!(control.ids(), ["beside"]);
    drop((persister, store));
    std::fs::remove_dir_all(&path).unwrap();
}

/// A group that no command makes follows the last writer of its rows as well.
#[test]
fn a_group_of_nobody_waits_for_the_operation_that_wrote_a_row_of_it() {
    let (store, control, path) = open("kept-group", PATIENT);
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
        assert!(grouped.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(control.ids().is_empty());
    });
    unstored.wait().unwrap();
    store.flush().unwrap();
    assert_eq!(control.ids(), ["shared", "shared"]);
    drop(persister);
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

/// Others see the rows of a group before it is handed over. An answer that
/// rests on them waits for it.
#[test]
fn a_group_that_is_being_made_is_waited_for() {
    let (store, _control, path) = open("kept-announced", PATIENT);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let context = Arc::new(server.ctx());
    let persister = store.persister();
    let (read, answer) = (Arc::clone(&context), flume::unbounded());
    let ((), unstored) = Operation::run(|| {
        let record = made_by("ann", "group", note("n1"));
        persister.announce(&record);
        let reads = spawn(move || {
            let id = StoreNoteId::from(Arc::<str>::from("n1"));
            read.operate(|| read.entity_snapshot::<StoreNote>(&id)).1
        });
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
