//! The redb journal keeps the same contract as the memory journal.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects
)]

mod common;

use myko_journal_redb::{Options, RedbJournal};

#[test]
fn the_redb_journal_keeps_the_journal_contract() -> Result<(), String> {
    let dir = common::scratch();
    let path = dir.path().join("journal.redb");
    let open = || {
        RedbJournal::open(&path, Options::default())
            .unwrap_or_else(|error| panic!("the journal did not open: {error}"))
    };
    myko_journal::conformance(open, |journal| {
        drop(journal);
        open()
    })
}

#[test]
fn a_journal_on_a_backend_keeps_the_journal_contract() -> Result<(), String> {
    let dir = common::scratch();
    let path = dir.path().join("backend.redb");
    let open = || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap_or_else(|error| panic!("{error}"));
        let backend =
            redb::backends::FileBackend::new(file).unwrap_or_else(|error| panic!("{error}"));
        RedbJournal::open_backend(backend, Options::default())
            .unwrap_or_else(|error| panic!("the journal did not open: {error}"))
    };
    myko_journal::conformance(open, |journal| {
        drop(journal);
        open()
    })?;
    myko_journal::conformance(
        || {
            RedbJournal::open_backend(redb::backends::InMemoryBackend::new(), Options::default())
                .unwrap_or_else(|error| panic!("the journal did not open: {error}"))
        },
        |journal| journal,
    )
}
