//! A start logs each command that a crash interrupted, until an operator has
//! seen it. Alone in its process, because it reads what every thread logs.
#![allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]

mod common;

use common::{
    Log,
    held::{close, cut, note, open, open_again},
};
use myko::server::Operation;
use myko_node_store::StoreOptions;
use myko_server::DurableStore as _;

#[test]
fn a_start_logs_a_command_that_was_interrupted_until_it_was_seen() {
    let options = StoreOptions::default();
    let (store, control, path) = open("logged-before", options);
    let persister = store.persister();
    let ((), unstored) = Operation::run(|| {
        persister.persist(note("half")).unwrap();
        store.flush().unwrap();
    });
    let end = *control.ends().last().unwrap();
    unstored.wait().unwrap();
    drop(persister);
    let (control, folder) = cut(&control, &path, end, "logged-after");
    close(store, &path);

    let lines = Log::default().every_thread();
    let logged = |id: &str| {
        let errors = lines();
        errors
            .iter()
            .filter(|line| line.contains(" ERROR ") && line.contains(id))
            .count()
    };
    let store = open_again(&control, &folder, options);
    let listed = store.persister().interrupted();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let one = listed.first().unwrap();
    assert_eq!(logged(&one.id), 1);
    store.close().unwrap();
    drop(store);

    let store = open_again(&control, &folder, options);
    assert_eq!(logged(&one.id), 2);
    store
        .persister()
        .see_interrupted(std::slice::from_ref(&one.id))
        .unwrap();
    store.close().unwrap();
    drop(store);

    let store = open_again(&control, &folder, options);
    assert_eq!(logged(&one.id), 2);
    close(store, &folder);
}
