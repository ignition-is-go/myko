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
