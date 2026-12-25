//! A disk that hangs. Nobody is told what a kill can take back, nobody else
//! stops, and all that says so says the same.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{net::TcpListener, sync::Arc, time::Duration};

use common::{
    caller::Caller,
    held::{Control, LIMIT, Release, note, open},
    note::{DeleteStoreNote, DeleteStoreNotes},
    put::{CountNotes, Glance, PutNew, PutNote},
};
use myko::server::{NotStored, Operation};
use myko_node_store::{FLUSH_TIMEOUT_ENV, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};

/// How long a test waits to be sure something did not happen.
const QUIET: Duration = Duration::from_millis(300);

/// The rows of these tests that the disk holds a change of. A connection
/// makes rows of its own.
fn rows(control: &Control) -> Vec<String> {
    let mut ids = control.ids();
    ids.retain(|id| id.len() <= 4);
    ids
}

/// A command that found nothing to delete says so only once nothing can bring
/// the row back.
#[test]
fn a_delete_that_is_tried_again_while_the_disk_hangs_does_not_say_that_it_is_done() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(1)),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("hangs-delete", options);
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let server = MykoServer::builder()
        .with_bind_addr(address)
        .with_store(store.clone())
        .build();
    store.persister().persist(note("n0")).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.spawn(async move { server.run().await });
    let caller = Caller::connect(address);
    let delete = DeleteStoreNotes {
        ids: vec!["n0".into()],
    };
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    for _ in 0..2 {
        let error = caller.call(&delete)(LIMIT).unwrap().unwrap_err();
        assert!(error.contains("not known to be on the disk"), "{error}");
        assert_eq!(rows(&control), ["n0"], "a kill now brings the row back");
    }
    drop(release);
    assert_eq!(caller.call(&delete)(LIMIT), Some(Ok(())));
    assert_eq!(rows(&control), ["n0", "n0"]);
    store.close().unwrap();
    runtime.shutdown_background();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

/// Every answer of a command that wrote nothing, over a connection.
#[test]
fn each_answer_that_rests_on_a_change_waits_until_the_change_is_stored() {
    let (store, control, path) = open("hangs-kinds", StoreOptions::default());
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    store.persister().persist(note("gone")).unwrap();
    let server = MykoServer::builder()
        .with_bind_addr(address)
        .with_store(store.clone())
        .build();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.spawn(async move { server.run().await });
    let caller = Caller::connect(address);
    let glance = |id: &str| caller.ask(&Glance { id: id.into() });
    // With an answer the row of the connection is written too.
    assert!(glance("gone")(LIMIT).unwrap().is_ok());
    store.flush().unwrap();
    let count = || caller.ask(&CountNotes {});
    let put_new = |id: &str| caller.ask(&PutNew { id: id.into() });
    let delete = |id: &str| caller.ask(&DeleteStoreNote { id: id.into() });
    let delete_many = |id: &str| {
        caller.ask(&DeleteStoreNotes {
            ids: vec![id.into()],
        })
    };
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);

    // Nothing waits, so the disk is not asked.
    assert!(glance("gone")(LIMIT).unwrap().is_ok());
    assert!(glance("n1")(LIMIT).unwrap().is_err());
    assert_eq!(count()(LIMIT).unwrap().unwrap()["rows"], 1);
    assert!(delete("n1")(LIMIT).unwrap().is_err());
    assert_eq!(
        delete_many("n1")(LIMIT).unwrap().unwrap()["deletedCount"],
        0
    );
    assert_eq!(rows(&control), ["gone"]);

    let put = caller.ask(&PutNote {
        id: "n1".into(),
        title: "t".into(),
    });
    let deleted = delete("gone");
    control.until_holds(1);
    let seen = [glance("n1"), count(), put_new("n1")];
    let missed = [glance("gone"), delete("gone")];
    let none = delete_many("gone");
    std::thread::sleep(QUIET);
    let answers = seen.iter().chain(&missed);
    assert!(
        answers
            .into_iter()
            .all(|answer| answer(QUIET / 10).is_none())
    );
    assert_eq!(none(QUIET), None, "it said that nothing is there to delete");
    drop(release);
    assert!(put(LIMIT).unwrap().is_ok());
    assert!(deleted(LIMIT).unwrap().is_ok());
    let [looked, counted, refused] = seen.map(|answer| answer(LIMIT).unwrap());
    assert!(looked.is_ok(), "{looked:?}");
    assert_eq!(counted.unwrap()["rows"], 1);
    assert!(refused.unwrap_err().contains("the row exists"));
    for answer in missed {
        let error = answer(LIMIT).unwrap().unwrap_err();
        assert!(!error.contains("the disk"), "{error}");
    }
    assert_eq!(none(LIMIT).unwrap().unwrap()["deletedCount"], 0);
    store.close().unwrap();
    runtime.shutdown_background();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

/// The first command that meets a disk that hangs has nobody behind it who
/// would show that something waits.
#[test]
fn one_command_on_a_disk_that_hangs_has_the_health_and_its_error_say_so() {
    let limit = Duration::from_millis(600);
    let options = StoreOptions {
        flush_limit: Some(limit),
        stall_limit: Some(limit),
        ..StoreOptions::default()
    };
    let (store, control, path) = open("hangs-one", options);
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| persister.persist(note("n1")).unwrap());
    let answer = unstored.wait();
    let failure = store.status().failure;
    let Err(NotStored::Unknown(why)) = answer else {
        panic!("{answer:?}");
    };
    assert!(why.contains(FLUSH_TIMEOUT_ENV), "{why}");
    assert!(why.contains("nothing reached the disk"), "{why}");
    assert!(!why.contains("another command"), "{why}");
    assert!(failure.is_some(), "the health says that all is well");
    assert!(persister.health().stalled().is_some());
    drop(release);
    store.flush().unwrap();
    assert_eq!(store.status().failure, None);
    store.close().unwrap();
    drop((store, persister));
    std::fs::remove_dir_all(&path).unwrap();
}

/// A service that waits for its own write in a task holds up no other task,
/// also when there is one worker.
#[test]
fn a_service_that_waits_for_its_write_gives_its_worker_to_others() {
    let (store, control, path) = open("hangs-worker", StoreOptions::default());
    let server = MykoServer::builder().with_store(store.clone()).build();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    let persister = store.persister();
    let waits = runtime.spawn(async move {
        let ((), unstored) = Operation::run(|| persister.persist(note("n1")).unwrap());
        unstored.wait()
    });
    control.until_holds(1);
    std::thread::sleep(QUIET);
    let (told, hears) = std::sync::mpsc::channel();
    runtime.spawn(async move { told.send(()) });
    assert!(hears.recv_timeout(LIMIT).is_ok(), "the worker waits too");
    assert!(!waits.is_finished());
    drop(release);
    assert!(runtime.block_on(waits).unwrap().is_ok());
    store.close().unwrap();
    runtime.shutdown_background();
    drop((server, store));
    std::fs::remove_dir_all(&path).unwrap();
}
